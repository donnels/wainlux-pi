//! Log retention: deletes run-log entries, job traces and retained HAT recordings older than the window.

use crate::{now, trace, App};
use serde_json::{json, Value};
use std::io::Write;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, UNIX_EPOCH};

pub const DEFAULT_DAYS: u64 = 90;
const CHECK_INTERVAL: Duration = Duration::from_secs(3600);
const BUSY_RETRY: Duration = Duration::from_secs(60);

/// Seconds since the epoch at which the entry was recorded, if it carries a timestamp.
fn entry_time(entry: &Value) -> Option<u64> {
    entry["at"].as_u64()
        .or_else(|| entry["at_ms"].as_u64().map(|ms| ms / 1000))
        .or_else(|| entry["outcome"]["ended"].as_u64())
}

/// Rewrites a JSON-lines file without entries older than `cutoff`. Entries without a timestamp are kept.
pub(crate) fn prune_jsonl(path: &Path, cutoff: u64) -> std::io::Result<usize> {
    let _guard = trace::LOG_LOCK.lock().unwrap_or_else(|error| error.into_inner());
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(0),
        Err(error) => return Err(error),
    };
    let mut kept = String::with_capacity(text.len());
    let mut removed = 0;
    for line in text.lines() {
        let expired = serde_json::from_str::<Value>(line).ok().and_then(|entry| entry_time(&entry)).is_some_and(|at| at < cutoff);
        if expired {
            removed += 1;
        } else {
            kept.push_str(line);
            kept.push('\n');
        }
    }
    if removed > 0 {
        let temporary = path.with_extension("jsonl.retention");
        let mut file = std::fs::File::create(&temporary)?;
        file.write_all(kept.as_bytes())?;
        file.sync_all()?;
        if let Ok(metadata) = std::fs::metadata(path) {
            let _ = std::fs::set_permissions(&temporary, metadata.permissions());
        }
        std::fs::rename(&temporary, path)?;
    }
    Ok(removed)
}

fn modified_secs(path: &Path) -> Option<u64> {
    std::fs::metadata(path).ok()?.modified().ok()?.duration_since(UNIX_EPOCH).ok().map(|d| d.as_secs())
}

/// Newest modification time of a directory and the files directly inside it.
fn newest_modified(directory: &Path) -> Option<u64> {
    let own = modified_secs(directory);
    let children = std::fs::read_dir(directory).ok()?.flatten().filter_map(|entry| modified_secs(&entry.path()));
    children.chain(own).max()
}

/// Removes job directories whose newest file is older than `cutoff`.
pub(crate) fn prune_job_dirs(jobs_dir: &Path, cutoff: u64) -> usize {
    let Ok(entries) = std::fs::read_dir(jobs_dir) else { return 0; };
    entries.flatten()
        .map(|entry| entry.path())
        .filter(|path| path.is_dir() && newest_modified(path).is_some_and(|at| at < cutoff))
        .filter(|path| std::fs::remove_dir_all(path).is_ok())
        .count()
}

/// Removes retained recordings older than `cutoff`.
pub(crate) fn prune_recordings(directory: &Path, cutoff: u64) -> usize {
    let Ok(entries) = std::fs::read_dir(directory) else { return 0; };
    entries.flatten()
        .map(|entry| entry.path())
        .filter(|path| path.extension().is_some_and(|ext| ext == "wav"))
        .filter(|path| modified_secs(path).is_some_and(|at| at < cutoff))
        .filter(|path| std::fs::remove_file(path).is_ok())
        .count()
}

fn idle(app: &App) -> bool {
    let running = app.state.lock().unwrap_or_else(|error| error.into_inner()).workflow.running();
    let recording = app.hat_recording.lock().unwrap_or_else(|error| error.into_inner()).busy();
    !running && !recording
}

/// Applies the retention window once and records a `retention` event when anything was removed.
pub(crate) fn apply(app: &App) -> Value {
    let cutoff = now().saturating_sub(app.log_retention_days.saturating_mul(86_400));
    let data_dir = Path::new(&app.log_path).parent().unwrap_or(Path::new("."));
    let log_entries = prune_jsonl(Path::new(&app.log_path), cutoff).unwrap_or_else(|error| {
        eprintln!("retention: {}: {error}", app.log_path);
        0
    });
    let audit_entries = prune_jsonl(&data_dir.join("auth/audit.jsonl"), cutoff).unwrap_or(0);
    let jobs = prune_job_dirs(Path::new(&app.jobs_dir), cutoff);
    let recordings = prune_recordings(Path::new(&app.hat_recording_dir), cutoff);
    let summary = json!({
        "event": "retention",
        "retention_days": app.log_retention_days,
        "cutoff": cutoff,
        "log_entries": log_entries,
        "audit_entries": audit_entries,
        "job_dirs": jobs,
        "recordings": recordings,
        "at": now(),
    });
    if log_entries + audit_entries + jobs + recordings > 0 {
        trace::log(app, summary.clone());
    }
    summary
}

/// Runs retention at startup, then hourly whenever no run or HAT recording is active.
pub(crate) fn start(app: &Arc<App>) {
    apply(app);
    let app = app.clone();
    std::thread::spawn(move || loop {
        std::thread::sleep(CHECK_INTERVAL);
        while !idle(&app) {
            std::thread::sleep(BUSY_RETRY);
        }
        apply(&app);
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("wainlux-retention-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn reads_every_timestamp_shape() {
        assert_eq!(entry_time(&json!({"at": 10})), Some(10));
        assert_eq!(entry_time(&json!({"at_ms": 10_500})), Some(10));
        assert_eq!(entry_time(&json!({"event": "ran", "outcome": {"ended": 7}})), Some(7));
        assert_eq!(entry_time(&json!({"event": "mode"})), None);
    }

    #[test]
    fn prunes_only_expired_timestamped_lines() {
        let dir = temp_dir("jsonl");
        let path = dir.join("runs.jsonl");
        std::fs::write(&path, "{\"at\":5}\n{\"at\":50}\n{\"event\":\"untimed\"}\nnot json\n{\"outcome\":{\"ended\":1}}\n").unwrap();
        assert_eq!(prune_jsonl(&path, 10).unwrap(), 2);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "{\"at\":50}\n{\"event\":\"untimed\"}\nnot json\n");
        assert_eq!(prune_jsonl(&dir.join("missing.jsonl"), 10).unwrap(), 0);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn keeps_recent_job_dirs_and_recordings() {
        let dir = temp_dir("files");
        std::fs::create_dir_all(dir.join("jobs/a1")).unwrap();
        std::fs::write(dir.join("jobs/a1/trace.jsonl"), "x").unwrap();
        std::fs::write(dir.join("r1.wav"), "x").unwrap();
        std::fs::write(dir.join("note.txt"), "x").unwrap();
        assert_eq!(prune_job_dirs(&dir.join("jobs"), 0), 0);
        assert_eq!(prune_recordings(&dir, 0), 0);
        let future = now() + 60;
        assert_eq!(prune_job_dirs(&dir.join("jobs"), future), 1);
        assert_eq!(prune_recordings(&dir, future), 1);
        assert!(dir.join("note.txt").exists());
        std::fs::remove_dir_all(dir).unwrap();
    }
}

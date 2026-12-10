//! Audit log, streamed per-attempt trace files, delivery rotation, and compact job inspection.

use crate::{now, valid_attempt_id, App};
use laser::ReceiveTraceEvent;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::sync::{Arc, Mutex};

#[derive(Default)]
pub(crate) struct TraceFileState {
    file: Option<std::io::BufWriter<File>>,
    bytes: usize,
    received_bytes: usize,
    events: usize,
    last_progress: Option<u8>,
    truncated: bool,
    max_bytes: usize,
}

pub(crate) fn finalize_trace_file(app: &App, attempt_id: &str, writer: &Arc<Mutex<TraceFileState>>, trace_timing: Value, run_ok: bool, trace_raster: bool) -> Value {
    let mut trace = writer.lock().unwrap_or_else(|error| error.into_inner());
    let flush_ok = trace.file.as_mut().is_some_and(|file| file.flush().and_then(|_| file.get_ref().sync_all()).is_ok());
    if !flush_ok {
        trace.truncated = true;
    }
    let summary = json!({
        "path": format!("jobs/{attempt_id}/trace.jsonl"),
        "events": trace.events,
        "bytes": trace.bytes,
        "bytes_captured": trace.received_bytes,
        "last_progress": trace.last_progress,
        "truncated": trace.truncated,
        "complete": !trace.truncated,
        "duration_ms": trace_timing["duration_ms"],
        "started_at_unix_ms": trace_timing["started_at_unix_ms"],
        "run_completed": true,
        "run_ok": run_ok,
        "raster_payload_included": trace_raster,
    });
    let _ = std::fs::write(format!("{}/{attempt_id}/trace-summary.json", app.jobs_dir), summary.to_string());
    summary
}

pub(crate) fn create_trace_file(app: &App, attempt_id: &str) -> std::io::Result<Arc<Mutex<TraceFileState>>> {
    std::fs::create_dir_all(&app.jobs_dir)?;
    let space = std::process::Command::new("df").args(["-Pk", &app.jobs_dir]).output()?;
    if !space.status.success() {
        return Err(std::io::Error::new(std::io::ErrorKind::Other, "could not read free space for trace reservation"));
    }
    let output = String::from_utf8_lossy(&space.stdout);
    let available_kib = output
        .lines()
        .last()
        .and_then(|line| line.split_whitespace().nth(3))
        .and_then(|value| value.parse::<u64>().ok())
        .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::Other, "could not parse free space for trace reservation"))?;
    let reserve = (app.run_trace_max_bytes as u64).saturating_add(1024 * 1024);
    if available_kib.saturating_mul(1024) < reserve {
        return Err(std::io::Error::new(std::io::ErrorKind::Other, "insufficient free space for the configured trace limit"));
    }
    let directory = format!("{}/{}", app.jobs_dir, attempt_id);
    std::fs::create_dir_all(&directory)?;
    let file = OpenOptions::new().create(true).append(true).open(format!("{directory}/trace.jsonl"))?;
    Ok(Arc::new(Mutex::new(TraceFileState {
        file: Some(std::io::BufWriter::new(file)),
        bytes: 0,
        received_bytes: 0,
        events: 0,
        last_progress: None,
        truncated: false,
        max_bytes: app.run_trace_max_bytes,
    })))
}

fn trace_event_json(event: &ReceiveTraceEvent) -> Value {
    json!({
        "at_ms": event.at_ms,
        "job_index": event.job_index,
        "phase": event.phase,
        "kind": event.kind,
        "byte": event.byte.map(|byte| format!("{byte:02X}")),
        "frame": event.frame,
        "frame_bytes": event.frame_bytes.as_ref().map(|bytes| bytes.iter().map(|byte| format!("{byte:02X}")).collect::<Vec<_>>().join(" ")),
        "percent": event.percent,
        "quiet_ms": event.quiet_ms,
        "metadata": event.metadata,
    })
}

pub(crate) fn write_trace_event(writer: &Arc<Mutex<TraceFileState>>, event: &ReceiveTraceEvent) {
    let mut trace = writer.lock().unwrap_or_else(|error| error.into_inner());
    if trace.truncated {
        return;
    }
    let mut line = trace_event_json(event).to_string();
    line.push('\n');
    if trace.bytes.saturating_add(line.len()) > trace.max_bytes {
        trace.truncated = true;
        return;
    }
    if let Some(file) = trace.file.as_mut() {
        if file.write_all(line.as_bytes()).is_err() {
            trace.truncated = true;
            return;
        }
        trace.bytes += line.len();
        if event.byte.is_some() {
            trace.received_bytes += 1;
        }
        if event.kind == "status_frame" {
            trace.last_progress = event.percent;
        }
        trace.events += 1;
    } else {
        trace.truncated = true;
    }
}

pub(crate) fn pending_deliveries(app: &App) -> Vec<String> {
    let Ok(entries) = std::fs::read_dir(&app.jobs_dir) else { return Vec::new(); };
    let mut pending = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        let Some(name) = entry.file_name().to_str().map(str::to_owned) else { continue; };
        if !valid_attempt_id(&name) {
            continue;
        }
        if std::fs::read_to_string(path.join("delivery.json"))
            .is_ok_and(|status| status.contains("pending") || status.contains("not_configured"))
        {
            pending.push(name);
        }
    }
    pending.sort();
    pending
}

pub(crate) fn finalize_delivery(app: &App, attempt_id: &str) {
    let directory = format!("{}/{attempt_id}", app.jobs_dir);
    if std::path::Path::new(&directory).is_dir() {
        let _ = std::fs::write(format!("{directory}/delivery.json"), "{\"status\":\"delivered\"}");
    }
    rotate_delivered_jobs(app);
}

pub(crate) fn record_delivery_error(app: &App, attempt_id: &str, error: &str) {
    let directory = format!("{}/{attempt_id}", app.jobs_dir);
    if std::path::Path::new(&directory).is_dir() {
        let detail = json!({"status": "pending", "last_error": error, "updated_at": now()});
        let _ = std::fs::write(format!("{directory}/delivery.json"), detail.to_string());
    }
}

pub(crate) fn rotate_delivered_jobs(app: &App) {
    let runs: Vec<String> = read_log(app)
        .into_iter()
        .filter(|entry| entry["event"] == "ran")
        .filter_map(|entry| entry["attempt"]["id"].as_str().map(str::to_owned))
        .collect();
    let keep_from = runs.len().saturating_sub(10);
    for attempt_id in runs.iter().take(keep_from) {
        let directory = format!("{}/{attempt_id}", app.jobs_dir);
        let delivered = std::fs::read_to_string(format!("{directory}/delivery.json"))
            .is_ok_and(|status| status.contains("delivered"));
        if delivered {
            let _ = std::fs::remove_dir_all(directory);
        }
    }
}

pub(crate) fn log(app: &App, entry: Value) {
    let line = format!("{entry}\n");
    let file = OpenOptions::new().create(true).append(true).open(&app.log_path);
    if let Err(e) = file.and_then(|mut f| f.write_all(line.as_bytes())) {
        eprintln!("log write failed: {e}: {line}");
    }
}

pub(crate) fn read_log(app: &App) -> Vec<Value> {
    std::fs::read_to_string(&app.log_path)
        .unwrap_or_default()
        .lines()
        .filter_map(|l| serde_json::from_str(l).ok())
        .collect()
}

pub(crate) fn pending_verdicts(app: &App) -> Vec<Value> {
    let entries = read_log(app);
    entries
        .iter()
        .filter(|entry| {
            entry["event"] == "ran"
                && !entries.iter().any(|record| {
                    (record["event"] == "verdict" && record["id"] == entry["attempt"]["id"])
                        || (record["event"] == "clear" && record["attempt_id"] == entry["attempt"]["id"])
                })
        })
        .cloned()
        .collect()
}

fn short_text(value: &Value, limit: usize) -> Value {
    let Some(text) = value.as_str() else { return Value::Null; };
    let mut chars = text.chars();
    let clipped = chars.by_ref().take(limit).collect::<String>();
    if chars.next().is_some() {
        json!(format!("{}…", clipped.trim_end()))
    } else {
        json!(clipped)
    }
}

pub(crate) fn job_toc(app: &App, limit: usize) -> Vec<Value> {
    let entries = read_log(app);
    let verdicts: HashMap<String, Value> = entries
        .iter()
        .filter(|entry| entry["event"] == "verdict")
        .map(|entry| (entry["id"].as_str().unwrap_or_default().to_owned(), entry.clone()))
        .collect();
    let jobs: Vec<Value> = entries
        .iter()
        .filter(|entry| entry["event"] == "ran")
        .map(|entry| {
            let attempt_id = entry["attempt"]["id"].as_str().unwrap_or_default();
            let trace = entry["outcome"]["receive_trace"].clone();
            let delivery: Value = std::fs::read_to_string(format!("{}/{attempt_id}/delivery.json", app.jobs_dir))
                .ok()
                .and_then(|text| serde_json::from_str(&text).ok())
                .unwrap_or_else(|| json!({"status": "not_configured"}));
            let verdict = verdicts.get(attempt_id).map(|value| {
                json!({
                    "status": value["status"],
                    "ok": value["status"] == "ok",
                    "at": value["at"],
                    "comment": short_text(&value["comment"], 120),
                })
            });
            json!({
                "attempt_id": attempt_id,
                "started": entry["outcome"]["started"],
                "ended": entry["outcome"]["ended"],
                "step": entry["attempt"]["step"],
                "goal": short_text(&entry["attempt"]["goal"], 180),
                "stage": entry["attempt"]["stage_name"],
                "ok": entry["outcome"]["ok"],
                "saw": short_text(&entry["outcome"]["saw"], 180),
                "completion": completion_kind(entry["outcome"]["saw"].as_str().unwrap_or_default()),
                "elapsed_ms": entry["outcome"]["elapsed_ms"],
                "last_progress": trace["last_progress"],
                "trace_bytes_captured": trace["bytes_captured"],
                "trace_file_bytes": trace["bytes"],
                "trace_event_count": trace["events"],
                "trace_truncated": trace["truncated"],
                "trace_complete": trace["complete"],
                "raster_payload_included": trace["raster_payload_included"],
                "delivery": delivery,
                "verdict": verdict,
            })
        })
        .collect();
    let mut recent: Vec<Value> = jobs.into_iter().rev().take(limit).collect();
    recent.reverse();
    recent
}

fn completion_kind(saw: &str) -> &'static str {
    if saw.contains("end marker received") {
        "end_marker"
    } else if saw.contains("assumed complete") || saw.contains("assumed completion") {
        "silence_assumed"
    } else if saw.contains("reported complete") {
        "reported_complete"
    } else if saw.contains("cancelled") {
        "cancelled"
    } else if saw.is_empty() {
        "unknown"
    } else {
        "returned_or_failed"
    }
}

pub(crate) fn trace_window_file(app: &App, attempt_id: &str, count: usize, side: &str) -> Result<Value, (u16, &'static str)> {
    if !valid_attempt_id(attempt_id) {
        return Err((400, "invalid attempt ID"));
    }
    let base = format!("{}/{attempt_id}", app.jobs_dir);
    let events: Vec<Value> = std::fs::read_to_string(format!("{base}/trace.jsonl"))
        .map_err(|_| (404, "trace not found"))?
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .collect();
    let summary: Value = std::fs::read_to_string(format!("{base}/trace-summary.json"))
        .ok()
        .and_then(|text| serde_json::from_str(&text).ok())
        .unwrap_or_else(|| json!({}));
    let start = if side == "head" { 0 } else { events.len().saturating_sub(count) };
    let end = if side == "head" { events.len().min(count) } else { events.len() };
    Ok(json!({
        "attempt_id": attempt_id,
        "side": side,
        "event_count": summary["events"],
        "returned_events": end.saturating_sub(start),
        "bytes_captured": summary["bytes_captured"],
        "trace_file_bytes": summary["bytes"],
        "truncated": summary["truncated"],
        "complete": summary["complete"],
        "duration_ms": summary["duration_ms"],
        "events": &events[start..end],
    }))
}

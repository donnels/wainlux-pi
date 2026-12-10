//! HAT microphone recording for Real runs. One recorder at a time; the WAV is sent to the
//! analyzer after the run and deleted once the report exists.
//!
//! The recording and the run log share the Pi clock, so alignment needs no audible cue.
//! The optional calibration cue (`HAT_RECORDING_SYNC_CUE`) checks that alignment from the audio.

use crate::trace::log;
use crate::{attempt_recording_id, audio, now, now_ms, App, State};
use serde_json::{json, Value};
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{channel, Receiver};
use std::sync::Arc;
use std::time::Duration;

pub(crate) const RATE: u32 = 8_000;
pub(crate) const MAX_SECONDS_LIMIT: u64 = 4_000;
const BYTES_PER_SECOND: u64 = RATE as u64 * 2;
const SPACE_MARGIN_BYTES: u64 = 32 * 1024 * 1024;
const START_TIMEOUT: Duration = Duration::from_secs(5);
const POST_ROLL: Duration = Duration::from_secs(3);
const CUE_DURATION_MS: u64 = 2_000;
const CUE_LEAD_MS: u64 = 50;
const CUE_POST_LEAD: Duration = Duration::from_millis(700);
const ACTIVE_STATES: [&str; 4] = ["starting", "recording", "stopping", "uploading"];

pub(crate) struct Recorder {
    child: Child,
    stdin: Option<ChildStdin>,
    lines: Receiver<String>,
    attempt_id: String,
    path: PathBuf,
}

#[derive(Default)]
pub(crate) struct Slot {
    recorder: Option<Recorder>,
    status: Option<Value>,
}

impl Slot {
    pub(crate) fn busy(&self) -> bool {
        self.recorder.is_some()
            || self.status.as_ref().and_then(|status| status["state"].as_str()).is_some_and(|state| ACTIVE_STATES.contains(&state))
    }

    pub(crate) fn status(&self) -> Option<Value> {
        self.status.clone()
    }
}

fn set_status(app: &App, status: Value) {
    app.hat_recording.lock().unwrap_or_else(|error| error.into_inner()).status = Some(status);
}

fn update_status(app: &App, attempt_id: &str, fields: Value) {
    let mut slot = app.hat_recording.lock().unwrap_or_else(|error| error.into_inner());
    let mut status = slot.status.take().filter(|status| status["attempt_id"] == attempt_id).unwrap_or_else(|| json!({"attempt_id":attempt_id}));
    if let (Some(target), Value::Object(fields)) = (status.as_object_mut(), fields) {
        target.extend(fields);
    }
    slot.status = Some(status);
}

pub(crate) fn required_bytes(max_seconds: u64) -> u64 {
    44 + max_seconds * BYTES_PER_SECOND + SPACE_MARGIN_BYTES
}

fn free_bytes(directory: &Path) -> Result<u64, String> {
    std::fs::create_dir_all(directory).map_err(|error| format!("{}: {error}", directory.display()))?;
    let output = Command::new("df").arg("-Pk").arg(directory).output().map_err(|error| format!("df: {error}"))?;
    if !output.status.success() {
        return Err(format!("df failed: {}", String::from_utf8_lossy(&output.stderr).trim()));
    }
    parse_df_available(&String::from_utf8_lossy(&output.stdout)).ok_or_else(|| "df output is not readable".into())
}

fn parse_df_available(output: &str) -> Option<u64> {
    let kib: u64 = output.lines().nth(1)?.split_whitespace().nth(3)?.parse().ok()?;
    Some(kib * 1024)
}

/// Reasons that need no network call. `run()` checks these while it holds the state lock.
pub(crate) fn local_unavailable_reason(app: &App, state: &State, slot: &Slot) -> Option<String> {
    if !app.hat_audio_input {
        return Some("HAT_AUDIO_INPUT is disabled".into());
    }
    if app.audio_analyzer_url.is_none() || app.audio_analyzer_token.is_none() {
        return Some("audio analyzer is not configured".into());
    }
    if slot.busy() {
        return Some("the previous HAT recording is still being processed".into());
    }
    if state.hat_audio_test || state.hat_microphone_test {
        return Some("a HAT audio test is active".into());
    }
    let required = required_bytes(app.hat_recording_max_seconds);
    match free_bytes(Path::new(&app.hat_recording_dir)) {
        Ok(free) if free < required => Some(format!(
            "not enough free space on the Pi: {} MB free, {} MB required",
            free / 1_000_000,
            required / 1_000_000
        )),
        Ok(_) => None,
        Err(error) => Some(format!("could not check free space: {error}")),
    }
}

pub(crate) fn availability(app: &App) -> Value {
    let reason = {
        let state = app.state.lock().unwrap_or_else(|error| error.into_inner());
        let slot = app.hat_recording.lock().unwrap_or_else(|error| error.into_inner());
        local_unavailable_reason(app, &state, &slot)
    };
    let reason = reason.or_else(|| (!audio::analyzer_is_available(app)).then(|| "audio analyzer is unreachable".into()));
    let free = if app.hat_audio_input { free_bytes(Path::new(&app.hat_recording_dir)).ok() } else { None };
    let status = app.hat_recording.lock().unwrap_or_else(|error| error.into_inner()).status();
    json!({
        "available": reason.is_none(),
        "reason": reason,
        "free_bytes": free,
        "required_bytes": required_bytes(app.hat_recording_max_seconds),
        "max_seconds": app.hat_recording_max_seconds,
        "sync_cue": app.hat_recording_sync_cue && app.hat_audio_output,
        "status": status,
    })
}

/// Marks the slot as starting so a concurrent run or HAT test sees it as busy.
pub(crate) fn reserve(slot: &mut Slot, attempt_id: &str) {
    slot.status = Some(json!({"attempt_id":attempt_id,"state":"starting"}));
}

fn remove_leftovers(directory: &Path) {
    if let Ok(entries) = std::fs::read_dir(directory) {
        for entry in entries.flatten() {
            if entry.path().extension().is_some_and(|extension| extension == "wav") {
                let _ = std::fs::remove_file(entry.path());
            }
        }
    }
}

fn stop_child(mut child: Child) {
    let _ = child.kill();
    let _ = child.wait();
}

/// Starts the recorder and plays the optional calibration cue. Returns the sync-marker fields.
/// The caller must have reserved the slot.
pub(crate) fn start(app: &App, attempt_id: &str) -> Result<Value, String> {
    let result = start_recorder(app, attempt_id);
    if let Err(error) = &result {
        set_status(app, json!({"attempt_id":attempt_id,"state":"failed","error":error}));
    }
    result
}

fn start_recorder(app: &App, attempt_id: &str) -> Result<Value, String> {
    let directory = PathBuf::from(&app.hat_recording_dir);
    std::fs::create_dir_all(&directory).map_err(|error| format!("{}: {error}", directory.display()))?;
    remove_leftovers(&directory);
    let path = directory.join(format!("{attempt_id}.wav"));
    let mut child = Command::new("hat-audio-capture")
        .arg("--record")
        .arg(&path)
        .args(["--max-seconds", &app.hat_recording_max_seconds.to_string(), "--rate", &RATE.to_string()])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .map_err(|error| format!("start hat-audio-capture: {error}"))?;
    let stdin = child.stdin.take();
    let stdout = child.stdout.take().ok_or("recorder stdout is unavailable")?;
    let (sender, lines) = channel();
    std::thread::spawn(move || {
        for line in BufReader::new(stdout).lines().map_while(Result::ok) {
            if sender.send(line).is_err() {
                break;
            }
        }
    });
    let audio_start_unix_ms = match lines.recv_timeout(START_TIMEOUT).ok().and_then(|line| line.strip_prefix("started_unix_ms=").and_then(|value| value.parse::<u64>().ok())) {
        Some(value) => value,
        None => {
            drop(stdin);
            stop_child(child);
            let _ = std::fs::remove_file(&path);
            return Err("HAT recorder did not start; check the HAT microphone".into());
        }
    };
    let mut marker = json!({"audio_start_unix_ms":audio_start_unix_ms,"audio_rate":RATE});
    if app.hat_recording_sync_cue && app.hat_audio_output {
        let digits = attempt_recording_id(attempt_id).unwrap_or_default();
        match Command::new("hat-audio-beep").args(["--sync-cue", &digits, "--rate", &RATE.to_string()]).output() {
            Ok(output) if output.status.success() => {
                // aplay returns after the buffer drains, so the cue started one cue length before its exit.
                let ended = now_ms();
                marker["calibration_cue"] = json!("preamble_dtmf6");
                marker["cue_start_unix_ms"] = json!(ended.saturating_sub(CUE_DURATION_MS) + CUE_LEAD_MS);
                marker["cue_duration_ms"] = json!(CUE_DURATION_MS);
                std::thread::sleep(CUE_POST_LEAD);
            }
            Ok(output) => marker["calibration_cue_error"] = json!(String::from_utf8_lossy(&output.stderr).trim()),
            Err(error) => marker["calibration_cue_error"] = json!(format!("start hat-audio-beep: {error}")),
        }
    }
    let mut slot = app.hat_recording.lock().unwrap_or_else(|error| error.into_inner());
    slot.recorder = Some(Recorder { child, stdin, lines, attempt_id: attempt_id.to_owned(), path });
    slot.status = Some(json!({"attempt_id":attempt_id,"state":"recording","started_unix_ms":audio_start_unix_ms,"max_seconds":app.hat_recording_max_seconds}));
    Ok(marker)
}

/// Stops and discards a recording whose run never started.
pub(crate) fn abort(app: &App, attempt_id: &str, reason: &str) {
    let recorder = {
        let mut slot = app.hat_recording.lock().unwrap_or_else(|error| error.into_inner());
        if slot.status.as_ref().is_some_and(|status| status["attempt_id"] == attempt_id) {
            slot.status = Some(json!({"attempt_id":attempt_id,"state":"cancelled","error":reason}));
        }
        slot.recorder.take_if(|recorder| recorder.attempt_id == attempt_id)
    };
    if let Some(mut recorder) = recorder {
        drop(recorder.stdin.take());
        stop_child(recorder.child);
        let _ = std::fs::remove_file(&recorder.path);
    }
}

/// Operator request to delete this attempt's HAT audio. Stops an active recorder and deletes
/// its WAV; an upload already in flight sees the `discard` flag and is skipped.
pub(crate) fn discard(app: &App, attempt_id: &str) -> Result<bool, (u16, &'static str)> {
    let recorder = {
        let mut slot = app.hat_recording.lock().unwrap_or_else(|error| error.into_inner());
        if let Some(status) = slot.status.as_mut().filter(|status| status["attempt_id"] == attempt_id) {
            if status["state"] == "starting" {
                return Err((409, "the HAT recording is starting; try again in a moment"));
            }
            if ACTIVE_STATES.contains(&status["state"].as_str().unwrap_or_default()) {
                status["discard"] = json!(true);
            }
            status["audio_deleted"] = json!(true);
        }
        slot.recorder.take_if(|recorder| recorder.attempt_id == attempt_id)
    };
    let stopped = recorder.is_some();
    if let Some(mut recorder) = recorder {
        drop(recorder.stdin.take());
        stop_child(recorder.child);
        let _ = std::fs::remove_file(&recorder.path);
        set_status(app, json!({"attempt_id":attempt_id,"state":"discarded"}));
        log(app, json!({"event":"hat_recording","attempt_id":attempt_id,"ok":false,"discarded":true,"retained":false,"at":now()}));
    }
    let leftover = PathBuf::from(&app.hat_recording_dir).join(format!("{attempt_id}.wav"));
    let deleted = std::fs::remove_file(leftover).is_ok();
    Ok(stopped || deleted)
}

fn discard_requested(app: &App, attempt_id: &str) -> bool {
    let slot = app.hat_recording.lock().unwrap_or_else(|error| error.into_inner());
    slot.status.as_ref().is_some_and(|status| status["attempt_id"] == attempt_id && status["discard"] == true)
}

fn parse_recorded(line: &str) -> Value {
    let mut fields = serde_json::Map::new();
    for field in line.trim_start_matches("recorded").split_whitespace() {
        if let Some((key, value)) = field.split_once('=') {
            let value = value
                .parse::<u64>()
                .map(|number| json!(number))
                .or_else(|_| value.parse::<f64>().map(|number| json!(number)))
                .unwrap_or_else(|_| json!(value));
            fields.insert(key.to_owned(), value);
        }
    }
    Value::Object(fields)
}

/// After the run is logged: keep recording for the post-roll, stop, upload and delete.
pub(crate) fn finish_after_run(app: &Arc<App>, attempt_id: &str) {
    {
        let slot = app.hat_recording.lock().unwrap_or_else(|error| error.into_inner());
        if !slot.recorder.as_ref().is_some_and(|recorder| recorder.attempt_id == attempt_id) {
            return;
        }
    }
    update_status(app, attempt_id, json!({"state":"stopping"}));
    let app = app.clone();
    let attempt_id = attempt_id.to_owned();
    std::thread::spawn(move || {
        std::thread::sleep(POST_ROLL);
        let Some(mut recorder) = app.hat_recording.lock().unwrap_or_else(|error| error.into_inner()).recorder.take() else { return; };
        drop(recorder.stdin.take());
        let exit = recorder.child.wait();
        let recorded = recorder.lines.iter().find(|line| line.starts_with("recorded ")).map(|line| parse_recorded(&line));
        let Some(recorded) = recorded.filter(|_| exit.as_ref().is_ok_and(|status| status.success())) else {
            let error = "HAT recorder failed; see the service log";
            let _ = std::fs::remove_file(&recorder.path);
            log(&app, json!({"event":"hat_recording","attempt_id":attempt_id,"ok":false,"error":error,"at":now()}));
            update_status(&app, &attempt_id, json!({"state":"failed","error":error}));
            return;
        };
        update_status(&app, &attempt_id, json!({"state":"uploading","seconds":recorded["seconds"],"bytes":recorded["bytes"],"stop_reason":recorded["reason"]}));
        let lock = audio::analysis_lock(&app, &attempt_id);
        let _guard = lock.lock().unwrap_or_else(|error| error.into_inner());
        if discard_requested(&app, &attempt_id) {
            let _ = std::fs::remove_file(&recorder.path);
            log(&app, json!({"event":"hat_recording","attempt_id":attempt_id,"ok":false,"recorded":recorded,"discarded":true,"retained":false,"at":now()}));
            update_status(&app, &attempt_id, json!({"state":"discarded"}));
            return;
        }
        let upload = std::fs::File::open(&recorder.path)
            .and_then(|file| file.metadata().map(|metadata| (file, metadata.len())))
            .map_err(|error| (500, format!("read HAT recording: {error}")))
            .and_then(|(file, length)| audio::forward_recording(&app, &attempt_id, file, length, "wav", "audio/wav"));
        match upload {
            Ok((report_url, timing)) => {
                let _ = std::fs::remove_file(&recorder.path);
                log(&app, json!({"event":"hat_recording","attempt_id":attempt_id,"ok":true,"recorded":recorded,"retained":false,"at":now()}));
                log(&app, json!({"event":"audio_analysis","attempt_id":attempt_id,"report_url":report_url,"has_audio":true,"source":"hat","timing":timing,"at":now()}));
                update_status(&app, &attempt_id, json!({"state":"analyzed","report_url":report_url}));
            }
            Err((_, error)) => {
                log(&app, json!({"event":"hat_recording","attempt_id":attempt_id,"ok":false,"recorded":recorded,"error":error,"retained":true,"at":now()}));
                update_status(&app, &attempt_id, json!({"state":"failed","error":format!("{error}; the WAV stays on the Pi until the next HAT recording")}));
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_available_space_from_posix_df() {
        let output = "Filesystem     1024-blocks    Used Available Capacity Mounted on\n/dev/root         59000000 18000000  41000000      31% /data\n";
        assert_eq!(parse_df_available(output), Some(41_000_000 * 1024));
        assert_eq!(parse_df_available("Filesystem\n"), None);
    }

    #[test]
    fn one_hour_fits_the_analyzer_upload_limit() {
        assert!(44 + MAX_SECONDS_LIMIT * BYTES_PER_SECOND <= 64 * 1024 * 1024);
        assert_eq!(required_bytes(3_600) - SPACE_MARGIN_BYTES, 44 + 57_600_000);
    }

    #[test]
    fn parses_the_recorder_summary() {
        let recorded = parse_recorded("recorded frames=8000 seconds=1.000 bytes=16044 reason=stopped");
        assert_eq!(recorded["seconds"], 1.0);
        assert_eq!(recorded["bytes"], 16044);
        assert_eq!(recorded["reason"], "stopped");
    }

    #[test]
    fn active_states_keep_the_slot_busy() {
        let mut slot = Slot::default();
        assert!(!slot.busy());
        reserve(&mut slot, "1-a");
        assert!(slot.busy());
        slot.status = Some(json!({"attempt_id":"1-a","state":"analyzed"}));
        assert!(!slot.busy());
    }
}

//! Optional external audio-analyzer client, phone upload endpoints, and artifact retention proxy.

use crate::trace::{log, read_log};
use crate::{attempt_recording_id, now, now_ms, raster_svg, request_header, respond_json, valid_attempt_id, App};
use serde_json::{json, Value};
use std::io::Read;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tiny_http::{Header, Request, Response};

const MAX_AUDIO_UPLOAD_BYTES: usize = 64 * 1024 * 1024;
const MAX_ANALYSIS_REPORT_BYTES: usize = 56 * 1024 * 1024;
pub(crate) const REPORT_CSP: &str = "default-src 'none'; script-src 'unsafe-inline'; style-src 'unsafe-inline'; media-src data: blob:; img-src data:";

fn read_html_report(response: ureq::Response) -> Result<Vec<u8>, (u16, &'static str)> {
    if !response.header("Content-Type").is_some_and(|value| value.to_ascii_lowercase().starts_with("text/html")) {
        return Err((502, "audio analyzer did not return an HTML report"));
    }
    let mut report = Vec::new();
    response
        .into_reader()
        .take((MAX_ANALYSIS_REPORT_BYTES + 1) as u64)
        .read_to_end(&mut report)
        .map_err(|_| (502, "could not read analysis report"))?;
    if report.is_empty() || report.len() > MAX_ANALYSIS_REPORT_BYTES {
        return Err((502, "audio report is invalid or too large"));
    }
    Ok(report)
}

fn analyzer_agent(connect_secs: u64, read_secs: u64) -> ureq::Agent {
    ureq::AgentBuilder::new()
        .timeout_connect(Duration::from_secs(connect_secs))
        .timeout_read(Duration::from_secs(read_secs))
        .build()
}

fn analyzer_base(app: &App) -> Result<(&str, &str), (u16, &'static str)> {
    let (Some(url), Some(token)) = (app.audio_analyzer_url.as_deref(), app.audio_analyzer_token.as_deref()) else {
        return Err((503, "analysis container is not configured"));
    };
    let Some(base) = url.strip_suffix("/api/analyze") else {
        return Err((503, "analysis URL must end with /api/analyze"));
    };
    Ok((base, token))
}

fn parse_analyzer_json(response: ureq::Response, err: &'static str) -> Result<Value, (u16, &'static str)> {
    let body = response.into_string().map_err(|_| (502, err))?;
    serde_json::from_str(&body).map_err(|_| (502, err))
}

pub(crate) fn analysis_lock(app: &App, attempt_id: &str) -> Arc<Mutex<()>> {
    let mut locks = app.analysis_locks.lock().unwrap_or_else(|error| error.into_inner());
    locks.entry(attempt_id.to_owned()).or_insert_with(|| Arc::new(Mutex::new(()))).clone()
}

pub(crate) fn audio_analyzer_availability(app: &App, req: Request) {
    respond_json(req, 200, json!({"available": analyzer_is_available(app)}));
}

pub(crate) fn analyzer_is_available(app: &App) -> bool {
    let Ok((base, token)) = analyzer_base(app) else { return false; };
    analyzer_agent(1, 1)
        .get(&format!("{base}/health"))
        .set("Authorization", &format!("Bearer {token}"))
        .call()
        .is_ok_and(|response| response.status() == 200)
}

pub(crate) fn analyze_run_log(app: &App, attempt_id: &str) -> Result<Value, (u16, &'static str)> {
    if !valid_attempt_id(attempt_id) {
        return Err((400, "invalid attempt ID"));
    }
    let attempt_lock = analysis_lock(app, attempt_id);
    let _guard = attempt_lock.lock().unwrap_or_else(|error| error.into_inner());
    let entries = read_log(app);
    let ran = entries
        .iter()
        .find(|entry| entry["event"] == "ran" && entry["attempt"]["id"] == attempt_id)
        .ok_or((409, "analysis requires a completed run"))?;
    let deleted_at = entries
        .iter()
        .rposition(|entry| entry["event"] == "artifact_deleted" && entry["attempt_id"] == attempt_id)
        .map_or(0, |index| index + 1);
    if let Some(existing) = entries
        .iter()
        .skip(deleted_at)
        .rev()
        .find(|entry| entry["event"] == "audio_analysis" && entry["attempt_id"] == attempt_id && entry["report_url"].is_string())
    {
        return Ok(existing.clone());
    }
    let (Some(url), Some(token)) = (app.audio_analyzer_url.as_deref(), app.audio_analyzer_token.as_deref()) else {
        return Err((503, "analysis container is not configured"));
    };
    if !analyzer_is_available(app) {
        return Err((503, "analysis container is unavailable"));
    }
    let started = Instant::now();
    let trace_path = format!("{}/{}/trace.jsonl", app.jobs_dir, attempt_id);
    let trace = std::fs::read_to_string(&trace_path).unwrap_or_default();
    let trace_summary: Value = std::fs::read_to_string(format!("{}/{}/trace-summary.json", app.jobs_dir, attempt_id))
        .ok()
        .and_then(|json| serde_json::from_str(&json).ok())
        .unwrap_or_else(|| json!({"complete": false, "events": 0, "bytes": 0}));
    let response = analyzer_agent(2, 15)
        .post(url)
        .set("Content-Type", "application/json")
        .set("Authorization", &format!("Bearer {token}"))
        .send_string(&json!({"attempt_id": attempt_id, "run_log": [ran], "trace_jsonl": trace, "trace_summary": trace_summary}).to_string());
    let response = match response {
        Ok(response) => response,
        Err(ureq::Error::Status(507, _)) => return Err((507, "analyzer storage capacity exceeded")),
        Err(ureq::Error::Status(_, _)) => return Err((502, "analysis container rejected the run artifact")),
        Err(_) => return Err((502, "analysis request failed")),
    };
    let timing: Value = response.header("X-Audio-Timing").and_then(|value| serde_json::from_str(value).ok()).unwrap_or_else(|| json!({}));
    let _ = read_html_report(response)?;
    let result = json!({
        "event": "audio_analysis",
        "attempt_id": attempt_id,
        "report_url": format!("/api/audio-analyses/{attempt_id}/report"),
        "has_audio": false,
        "timing": timing,
        "pi_total_ms": started.elapsed().as_millis() as u64,
        "at": now(),
    });
    log(app, result.clone());
    Ok(result)
}

pub(crate) fn set_analysis_pin(app: &App, attempt_id: &str, body: &str) -> Result<Value, (u16, &'static str)> {
    if !valid_attempt_id(attempt_id) {
        return Err((400, "invalid attempt ID"));
    }
    let request: Value = serde_json::from_str(body).map_err(|_| (400, "invalid pin request"))?;
    if !request["pinned"].is_boolean() {
        return Err((400, "pinned must be boolean"));
    }
    let (base, token) = analyzer_base(app)?;
    let response = analyzer_agent(2, 5)
        .post(&format!("{base}/api/pin/{attempt_id}"))
        .set("Authorization", &format!("Bearer {token}"))
        .send_string(&request.to_string())
        .map_err(|error| match error {
            ureq::Error::Status(507, _) => (507, "pinned artifact capacity exceeded"),
            _ => (502, "retention request failed"),
        })?;
    parse_analyzer_json(response, "invalid retention response")
}

pub(crate) fn analysis_retention(app: &App, attempt_id: &str) -> Result<Value, (u16, &'static str)> {
    if !valid_attempt_id(attempt_id) {
        return Err((400, "invalid attempt ID"));
    }
    let (base, token) = analyzer_base(app)?;
    let response = analyzer_agent(2, 5)
        .get(&format!("{base}/api/retention/{attempt_id}"))
        .set("Authorization", &format!("Bearer {token}"))
        .call()
        .map_err(|_| (404, "analysis not found"))?;
    parse_analyzer_json(response, "invalid retention response")
}

pub(crate) fn analysis_storage_summary(app: &App) -> Result<Value, (u16, &'static str)> {
    let (base, token) = analyzer_base(app)?;
    let response = analyzer_agent(2, 5)
        .get(&format!("{base}/api/retention"))
        .set("Authorization", &format!("Bearer {token}"))
        .call()
        .map_err(|_| (503, "analyzer retention service is unavailable"))?;
    parse_analyzer_json(response, "invalid retention response")
}

pub(crate) fn delete_analysis_artifacts(app: &App, attempt_id: &str) -> Result<Value, (u16, &'static str)> {
    if !valid_attempt_id(attempt_id) {
        return Err((400, "invalid attempt ID"));
    }
    let hat_discarded = crate::hat_recording::discard(app, attempt_id)?;
    let attempt_lock = analysis_lock(app, attempt_id);
    let _guard = attempt_lock.lock().unwrap_or_else(|error| error.into_inner());
    let analyzer = match analyzer_base(app) {
        Ok((base, token)) => match analyzer_agent(2, 5)
            .post(&format!("{base}/api/delete/{attempt_id}"))
            .set("Authorization", &format!("Bearer {token}"))
            .send_string("")
        {
            Ok(response) => parse_analyzer_json(response, "invalid deletion response")?,
            Err(ureq::Error::Status(404, _)) => Value::Null,
            Err(ureq::Error::Status(409, _)) => return Err((409, "attempt analysis is in progress")),
            Err(_) => return Err((502, "analyzer deletion request failed")),
        },
        Err(_) => Value::Null,
    };
    let pi_trace_deleted = std::fs::remove_file(format!("{}/{}/trace.jsonl", app.jobs_dir, attempt_id)).is_ok();
    let result = json!({"event": "artifact_deleted", "attempt_id": attempt_id, "deleted": true, "analyzer": analyzer, "hat_discarded": hat_discarded, "pi_trace_deleted": pi_trace_deleted, "at": now()});
    log(app, result.clone());
    Ok(result)
}

/// Removes the recording and/or the serial trace for an attempt, before or after analysis.
/// Audio: stops or discards the HAT recording on the Pi. Serial: deletes the Pi job trace.
/// Both are then removed from the analyzer when it holds the attempt.
pub(crate) fn redact_recording(app: &App, attempt_id: &str, body: &str) -> Result<Value, (u16, &'static str)> {
    if !valid_attempt_id(attempt_id) {
        return Err((400, "invalid attempt ID"));
    }
    let request: Value = serde_json::from_str(body).map_err(|_| (400, "invalid redact request"))?;
    let (Some(audio), Some(serial)) = (request["audio"].as_bool(), request["serial"].as_bool()) else {
        return Err((400, "audio and serial must be boolean"));
    };
    if !audio && !serial || request.as_object().is_some_and(|fields| fields.len() != 2) {
        return Err((400, "send audio and serial, at least one true"));
    }
    let hat_discarded = if audio { crate::hat_recording::discard(app, attempt_id)? } else { false };
    let trace_deleted = serial && std::fs::remove_file(format!("{}/{}/trace.jsonl", app.jobs_dir, attempt_id)).is_ok();
    let attempt_lock = analysis_lock(app, attempt_id);
    let _guard = attempt_lock.lock().unwrap_or_else(|error| error.into_inner());
    let analyzer = match analyzer_base(app) {
        Ok((base, token)) => match analyzer_agent(2, 120)
            .post(&format!("{base}/api/redact/{attempt_id}"))
            .set("Authorization", &format!("Bearer {token}"))
            .send_string(&json!({"audio":audio,"serial":serial}).to_string())
        {
            Ok(response) => parse_analyzer_json(response, "invalid redact response")?["removed"].clone(),
            Err(ureq::Error::Status(404, _)) => Value::Null,
            Err(ureq::Error::Status(409, _)) => return Err((409, "attempt analysis is in progress; try again when it finishes")),
            Err(_) => return Err((502, "analyzer redact request failed")),
        },
        Err(_) => Value::Null,
    };
    let result = json!({"event":"recording_redacted","attempt_id":attempt_id,"audio":audio,"serial":serial,"hat_discarded":hat_discarded,"pi_trace_deleted":trace_deleted,"analyzer":analyzer,"at":now()});
    log(app, result.clone());
    Ok(result)
}

fn audio_upload_events(app: &App, attempt_id: &str) -> Option<(String, Value)> {
    let entries = read_log(app);
    let ran = entries.iter().find(|entry| entry["event"] == "ran" && entry["attempt"]["id"] == attempt_id)?;
    if ran["attempt"]["mode"] != "real" {
        return None;
    }
    let expected_id = attempt_recording_id(attempt_id)?;
    let marker = entries
        .iter()
        .find(|entry| entry["event"] == "sync_marker" && entry["attempt_id"] == attempt_id && entry["recording_id"] == expected_id)?;
    Some((expected_id, json!([marker, ran])))
}

pub(crate) fn audio_upload_page(app: &App, req: Request, attempt_id: String, upload_token: Option<String>) {
    if !valid_attempt_id(&attempt_id) || audio_upload_events(app, &attempt_id).is_none() {
        respond_json(req, 404, json!({"error": "upload link is not valid for a completed Real attempt"}));
        return;
    }
    let attempt_json = serde_json::to_string(&attempt_id).unwrap();
    let token_json = serde_json::to_string(&upload_token).unwrap();
    let html = format!(r#"<!doctype html>
<html lang="en"><meta charset="utf-8"><meta name="viewport" content="width=device-width, initial-scale=1, viewport-fit=cover">
<title>Upload Voice Memo</title>
<style>
body{{font:16px system-ui,sans-serif;max-width:640px;margin:24px auto;padding:0 18px;color:#172633;background:#f8f9fc;line-height:1.5}}
h1{{font-size:24px}} label{{display:block;margin:20px 0}} input,button{{font:inherit;min-height:48px;max-width:100%}} button{{padding:8px 16px}} .meta{{color:#566978;font-size:13px}} #status{{min-height:48px}} a{{overflow-wrap:anywhere}}
</style>
<main>
<h1>Upload Voice Memo</h1>
<p class="meta">Attempt: <code>{attempt_id}</code></p>
<p>In Voice Memos, share the recording to Files first. Then choose the exported .m4a below.</p>
<label>Voice Memo <input id="recording" type="file" accept=".m4a,audio/mp4,.wav,audio/wav" required></label>
<button id="upload" type="button" disabled>Upload recording</button>
<p id="status" role="status" aria-live="polite"></p>
<a id="report" hidden>Open run analysis</a>
</main>
<script>
const attemptId={attempt_json}, uploadToken={token_json}, input=document.getElementById('recording'), button=document.getElementById('upload'), status=document.getElementById('status'), report=document.getElementById('report');
input.addEventListener('change',()=>{{button.disabled=!input.files||!input.files.length;}});
button.addEventListener('click',async()=>{{const file=input.files&&input.files[0];if(!file)return;if(file.size>64*1024*1024){{status.textContent='Recording exceeds the 64 MiB limit.';return;}}const type=file.type||(file.name.toLowerCase().endsWith('.wav')?'audio/wav':'audio/mp4');button.disabled=true;status.textContent='Uploading and analyzing…';try{{const headers={{'Content-Type':type,'X-Attempt-ID':attemptId}};if(uploadToken)headers['X-Upload-Token']=uploadToken;const response=await fetch('/api/audio-analyses',{{method:'POST',headers,body:file}});const result=await response.json();if(!response.ok)throw new Error(result.error||('HTTP '+response.status));status.textContent='Upload complete. The annotated run report is ready.';report.href=result.report_url;report.hidden=false;}}catch(error){{status.textContent='Upload failed: '+error.message;button.disabled=false;}}}});
</script></html>"#);
    let content_type = Header::from_bytes("Content-Type", "text/html; charset=utf-8").unwrap();
    let cache = Header::from_bytes("Cache-Control", "no-store").unwrap();
    let csp = Header::from_bytes("Content-Security-Policy", "default-src 'none'; script-src 'unsafe-inline'; style-src 'unsafe-inline'; connect-src 'self'; base-uri 'none'; form-action 'self'").unwrap();
    let _ = req.respond(Response::from_string(html).with_header(content_type).with_header(cache).with_header(csp));
}

pub(crate) fn audio_upload_qr(app: &App, req: Request, attempt_id: String) {
    if !valid_attempt_id(&attempt_id) || audio_upload_events(app, &attempt_id).is_none() {
        respond_json(req, 404, json!({"error": "upload link is not valid for a completed Real attempt"}));
        return;
    }
    let host = request_header(&req, "Host").unwrap_or("");
    if host.is_empty() || host.len() > 255 || !host.bytes().all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-' | b':' | b'[' | b']')) {
        respond_json(req, 400, json!({"error": "invalid request host"}));
        return;
    }
    let scheme = request_header(&req, "X-Forwarded-Proto").unwrap_or("http");
    let upload_url = if app.auth.enabled() {
        let token = app.auth.mint_upload_token(&attempt_id);
        format!("{scheme}://{host}/audio-upload/{attempt_id}?token={token}")
    } else {
        format!("{scheme}://{host}/audio-upload/{attempt_id}")
    };
    let raster = match compose::qr::qr(&upload_url, 800) {
        Ok(raster) => raster,
        Err(_) => {
            respond_json(req, 500, json!({"error": "could not create upload QR"}));
            return;
        }
    };
    let content_type = Header::from_bytes("Content-Type", "image/svg+xml; charset=utf-8").unwrap();
    let cache = Header::from_bytes("Cache-Control", "no-store").unwrap();
    let _ = req.respond(Response::from_string(raster_svg(&raster)).with_header(content_type).with_header(cache));
}

fn multipart_field_head(boundary: &str, name: &str, content_type: &str, filename: Option<&str>) -> Vec<u8> {
    let mut head = format!("--{boundary}\r\nContent-Disposition: form-data; name=\"{name}\"");
    if let Some(filename) = filename {
        head.push_str(&format!("; filename=\"{filename}\""));
    }
    head.push_str(&format!("\r\nContent-Type: {content_type}\r\n\r\n"));
    head.into_bytes()
}

fn append_multipart_field(body: &mut Vec<u8>, boundary: &str, name: &str, content_type: &str, filename: Option<&str>, value: &[u8]) {
    body.extend_from_slice(&multipart_field_head(boundary, name, content_type, filename));
    body.extend_from_slice(value);
    body.extend_from_slice(b"\r\n");
}

/// Streams a recording and its matching run-log events to the analyzer without buffering the audio.
/// Returns the report URL and the analyzer timing header extended with `analyzer_http_ms`.
pub(crate) fn forward_recording(app: &App, attempt_id: &str, audio: impl Read, audio_len: u64, suffix: &str, audio_type: &str) -> Result<(String, Value), (u16, String)> {
    let (Some(analyzer_url), Some(analyzer_token)) = (app.audio_analyzer_url.as_deref(), app.audio_analyzer_token.as_deref()) else {
        return Err((503, "audio analyzer is not configured on the Pi".into()));
    };
    let Some((expected_id, run_log)) = audio_upload_events(app, attempt_id) else {
        return Err((409, "upload requires a completed Real attempt with a matching sync marker".into()));
    };
    let boundary = format!("wainlux-{}", now_ms());
    let head = multipart_field_head(&boundary, "audio", audio_type, Some(&format!("recording.{suffix}")));
    let mut tail = b"\r\n".to_vec();
    append_multipart_field(&mut tail, &boundary, "attempt_id", "text/plain; charset=utf-8", None, attempt_id.as_bytes());
    append_multipart_field(&mut tail, &boundary, "expected_id", "text/plain; charset=utf-8", None, expected_id.as_bytes());
    append_multipart_field(&mut tail, &boundary, "run_log", "application/json", None, run_log.to_string().as_bytes());
    tail.extend_from_slice(format!("--{boundary}--\r\n").as_bytes());
    let length = head.len() as u64 + audio_len + tail.len() as u64;
    let body = std::io::Cursor::new(head).chain(audio.take(audio_len)).chain(std::io::Cursor::new(tail));
    let analyzer_started = Instant::now();
    let response = analyzer_agent(5, 930)
        .post(analyzer_url)
        .set("Content-Type", &format!("multipart/form-data; boundary={boundary}"))
        .set("Content-Length", &length.to_string())
        .set("Authorization", &format!("Bearer {analyzer_token}"))
        .send(body);
    let response = match response {
        Ok(response) => response,
        Err(ureq::Error::Status(status, _)) => return Err((502, format!("audio analyzer returned HTTP {status}"))),
        Err(_) => return Err((502, "audio analyzer request failed".into())),
    };
    let mut timing: Value = response.header("X-Audio-Timing").and_then(|value| serde_json::from_str(value).ok()).unwrap_or_else(|| json!({}));
    read_html_report(response).map_err(|(status, error)| (status, error.to_string()))?;
    timing["analyzer_http_ms"] = json!(analyzer_started.elapsed().as_millis() as u64);
    Ok((format!("/api/audio-analyses/{attempt_id}/report"), timing))
}

pub(crate) fn upload_audio(app: &Arc<App>, mut req: Request, actor: &crate::auth::Actor) {
    let pi_total_started = Instant::now();
    let attempt_id = request_header(&req, "X-Attempt-ID").map(str::to_owned).filter(|id| valid_attempt_id(id));
    let Some(attempt_id) = attempt_id else {
        respond_json(req, 400, json!({"error": "valid X-Attempt-ID header required"}));
        return;
    };
    let attempt_lock = analysis_lock(app, &attempt_id);
    let _analysis_guard = attempt_lock.lock().unwrap_or_else(|error| error.into_inner());
    let content_type = request_header(&req, "Content-Type").unwrap_or("").to_ascii_lowercase();
    let (suffix, audio_type) = if content_type.starts_with("audio/mp4") || content_type.starts_with("audio/m4a") || content_type.starts_with("audio/x-m4a") {
        ("m4a", "audio/mp4")
    } else if content_type.starts_with("audio/wav") || content_type.starts_with("audio/wave") {
        ("wav", "audio/wav")
    } else {
        respond_json(req, 415, json!({"error": "upload must be audio/mp4 or audio/wav"}));
        return;
    };
    let mut audio = Vec::new();
    let pi_receive_started = Instant::now();
    if req.as_reader().take((MAX_AUDIO_UPLOAD_BYTES + 1) as u64).read_to_end(&mut audio).is_err() {
        respond_json(req, 400, json!({"error": "could not read audio upload"}));
        return;
    }
    if audio.is_empty() || audio.len() > MAX_AUDIO_UPLOAD_BYTES {
        respond_json(req, 413, json!({"error": "audio must be non-empty and no larger than 64 MiB"}));
        return;
    }
    let pi_receive_ms = pi_receive_started.elapsed().as_millis() as u64;
    if app.audio_analyzer_url.is_none() || app.audio_analyzer_token.is_none() {
        respond_json(req, 503, json!({"error": "audio analyzer is not configured on the Pi"}));
        return;
    }
    if app.state.lock().unwrap().workflow.running() {
        respond_json(req, 409, json!({"error": "wait for the run to finish before uploading"}));
        return;
    }
    let pi_prepare_started = Instant::now();
    let audio_len = audio.len() as u64;
    let (report_url, mut analyzer_timing) = match forward_recording(app, &attempt_id, std::io::Cursor::new(audio), audio_len, suffix, audio_type) {
        Ok(result) => result,
        Err((status, error)) => {
            respond_json(req, status, json!({"error": error}));
            return;
        }
    };
    let analyzer_http_ms = analyzer_timing["analyzer_http_ms"].as_u64().unwrap_or(0);
    analyzer_timing["pi_receive_ms"] = json!(pi_receive_ms);
    analyzer_timing["pi_prepare_ms"] = json!((pi_prepare_started.elapsed().as_millis() as u64).saturating_sub(analyzer_http_ms));
    analyzer_timing["pi_total_ms"] = json!(pi_total_started.elapsed().as_millis() as u64);
    let mut event = json!({"event": "audio_analysis", "attempt_id": attempt_id, "report_url": report_url, "has_audio": true, "source": "upload", "timing": analyzer_timing.clone(), "at": now()});
    if app.auth.enabled() {
        event["actor"] = actor.audit_json();
    }
    log(app, event);
    respond_json(req, 200, json!({"report_url": report_url, "timing": analyzer_timing}));
}

pub(crate) fn get_audio_report(app: &App, req: Request, attempt_id: String) {
    if !valid_attempt_id(&attempt_id) {
        respond_json(req, 404, json!({"error": "report not found"}));
        return;
    }
    let (base_url, analyzer_token) = match analyzer_base(app) {
        Ok(pair) => pair,
        Err((status, error)) => {
            respond_json(req, status, json!({"error": error}));
            return;
        }
    };
    let report_url = format!("{base_url}/api/reports/{attempt_id}/report");
    let response = analyzer_agent(5, 10)
        .get(&report_url)
        .set("Authorization", &format!("Bearer {analyzer_token}"))
        .call();
    let response = match response {
        Ok(response) => response,
        Err(ureq::Error::Status(status, _)) => {
            respond_json(req, if status == 404 { 404 } else { 502 }, json!({"error": format!("audio analyzer returned HTTP {status}")}));
            return;
        }
        Err(_) => {
            respond_json(req, 503, json!({"error": "audio analyzer is unavailable"}));
            return;
        }
    };
    let report = match read_html_report(response) {
        Ok(report) => report,
        Err((status, error)) => {
            respond_json(req, status, json!({"error": error}));
            return;
        }
    };
    let html = Header::from_bytes("Content-Type", "text/html; charset=utf-8").unwrap();
    let cache = Header::from_bytes("Cache-Control", "no-store").unwrap();
    let csp = Header::from_bytes("Content-Security-Policy", REPORT_CSP).unwrap();
    let _ = req.respond(Response::from_data(report).with_header(html).with_header(cache).with_header(csp));
}

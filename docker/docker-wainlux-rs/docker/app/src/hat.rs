//! Optional LAFVIN HAT display, LED, speaker, microphone and maintenance handlers (ADR-033).

use crate::trace::{log, read_log};
use crate::{mode, now, now_ms, respond_json, App};
use hat_display::{hardware::St7789, Frame as HatFrame, Mode as HatMode, Rgb, State as HatState};
use serde::Deserialize;
use serde_json::{json, Value};
use std::sync::atomic::Ordering;
use std::sync::Arc;
use tiny_http::{Header, Request, Response};

const HAT_SPEAKER_RAW_MAX: u8 = 127;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct HatMaintenanceReq {
    active: bool,
}

pub(crate) fn set_maintenance(app: &Arc<App>, body: &str) -> (u16, Value) {
    let request: HatMaintenanceReq = match serde_json::from_str(body) {
        Ok(request) => request,
        Err(error) => return (400, json!({"error":error.to_string()})),
    };
    if request.active && !app.hat_display_available.load(Ordering::SeqCst) {
        return (503, json!({"error":"HAT_DISPLAY is disabled"}));
    }
    let mut state = app.state.lock().unwrap_or_else(|error| error.into_inner());
    if request.active && (state.workflow.running() || !state.workflow.idle()) {
        return (409, json!({"error":"finish or stop laser work before Pi/HAT maintenance"}));
    }
    state.hat_diagnostics_active_until_ms = request
        .active
        .then(|| now_ms().saturating_add(120_000));
    (200, json!({"active":request.active,"expires_after_ms":120_000}))
}

fn hat_state(
    phase: &str,
    real: bool,
    review_loaded: bool,
    audio_test: bool,
    microphone_test: bool,
    microphone_recording: bool,
    display_test: bool,
    percent: Option<u8>,
    outcome_ok: Option<bool>,
) -> HatState {
    let mode = if real { HatMode::Real } else { HatMode::Simulator };
    match phase {
        _ if audio_test => HatState::AudioTest { mode },
        _ if microphone_test => HatState::MicrophoneTest { mode, recording: microphone_recording },
        _ if display_test => HatState::DisplayTest { mode },
        "running" => HatState::Operating { mode, percent },
        "planned" => HatState::BurnPending { mode },
        "awaiting_verdict" if outcome_ok == Some(false) => HatState::Stopped { mode },
        "awaiting_verdict" => HatState::ReviewLoaded { mode },
        _ if review_loaded => HatState::ReviewLoaded { mode },
        _ => HatState::Ready { mode },
    }
}

fn current_hat_state(app: &App) -> HatState {
    let state = app.state.lock().unwrap_or_else(|error| error.into_inner());
    let diagnostic = state.hat_audio_test || state.hat_microphone_test || state.hat_display_test;
    let maintenance = state
        .hat_diagnostics_active_until_ms
        .is_some_and(|expires| now_ms() < expires);
    let mode = if app.simulated.load(Ordering::SeqCst) {
        HatMode::Simulator
    } else {
        HatMode::Real
    };
    if hat_offline_overrides_diagnostic(&app.driver, state.device.state, diagnostic) {
        if maintenance && state.workflow.phase() == "idle" {
            return HatState::SystemTest { mode };
        }
        return HatState::Offline;
    }
    if maintenance && !diagnostic && state.workflow.phase() == "idle" {
        return HatState::SystemTest { mode };
    }
    hat_state(
        state.workflow.phase(),
        !app.simulated.load(Ordering::SeqCst),
        state.review.is_some(),
        state.hat_audio_test,
        state.hat_microphone_test,
        state.hat_microphone_recording,
        state.hat_display_test,
        state.progress.and_then(|progress| progress.percent),
        state.workflow.outcome().map(|outcome| outcome.ok),
    )
}

fn hat_offline_overrides_diagnostic(driver: &str, device_state: &str, diagnostic: bool) -> bool {
    driver == "k6" && device_state != "ready" && !diagnostic
}

fn current_hat_led(app: &App, state: HatState) -> Rgb {
    let state_lock = app.state.lock().unwrap_or_else(|error| error.into_inner());
    if let Some(test_led) = state_lock.hat_led_test {
        return test_led;
    }
    state.led()
}

fn current_hat_led_blink(app: &App, state: HatState) -> bool {
    let state_lock = app.state.lock().unwrap_or_else(|error| error.into_inner());
    state_lock.hat_led_test.is_none() && state.blink_led()
}

fn hat_backlight_enabled(state: HatState, elapsed_secs: u64, off_secs: u64) -> bool {
    matches!(
        state,
        HatState::Operating { .. }
            | HatState::AudioTest { .. }
            | HatState::SystemTest { .. }
            | HatState::MicrophoneTest { .. }
            | HatState::DisplayTest { .. }
    ) || elapsed_secs < off_secs
}

pub(crate) fn start_display(app: Arc<App>, url: String, off_secs: u64) -> Result<(), String> {
    let mut display = St7789::open()?;
    display.initialize()?;
    display.set_backlight(true)?;
    let state = current_hat_state(&app);
    display.set_led(current_hat_led(&app, state));
    display.present(&HatFrame::render(&url, state)?)?;
    eprintln!("LAFVIN display ready; showing {state:?}");
    std::thread::spawn(move || {
        let mut previous = state;
        let mut previous_led = current_hat_led(&app, state);
        let mut previous_blink = false;
        let mut previous_activity_ms = app.hat_display_activity_ms.load(Ordering::SeqCst);
        let mut previous_backlight = true;
        loop {
            std::thread::sleep(std::time::Duration::from_millis(200));
            let state = current_hat_state(&app);
            if state != previous {
                app.hat_display_activity_ms.store(now_ms(), Ordering::SeqCst);
                match HatFrame::render(&url, state) {
                    Ok(frame) => match display.present(&frame) {
                        Ok(()) => {
                            previous = state;
                            eprintln!("LAFVIN display changed to {state:?}");
                        }
                        Err(error) => eprintln!("LAFVIN display update failed: {error}"),
                    },
                    Err(error) => eprintln!("LAFVIN display frame failed: {error}"),
                }
            }
            let led = current_hat_led(&app, state);
            let blink = current_hat_led_blink(&app, state);
            let visible_led = if blink && now_ms() / 1_000 % 2 == 1 {
                Rgb { red: false, green: false, blue: false }
            } else {
                led
            };
            if visible_led != previous_led || blink != previous_blink {
                display.set_led(visible_led);
                previous_led = visible_led;
                previous_blink = blink;
            }

            let activity_ms = app.hat_display_activity_ms.load(Ordering::SeqCst);
            let elapsed_secs = now_ms().saturating_sub(activity_ms) / 1000;
            let enabled = hat_backlight_enabled(state, elapsed_secs, off_secs);
            if activity_ms != previous_activity_ms || enabled != previous_backlight {
                if let Err(error) = display.set_backlight(enabled) {
                    eprintln!("LAFVIN display backlight update failed: {error}");
                } else {
                    previous_activity_ms = activity_ms;
                    previous_backlight = enabled;
                }
            }
        }
    });
    Ok(())
}

pub(crate) fn run_audio_test(app: &Arc<App>) -> (u16, Value) {
    if !app.hat_audio_output {
        return (503, json!({"error":"HAT_AUDIO_OUTPUT is disabled"}));
    }
    if let Err(result) = test_is_available(app) {
        return result;
    }
    {
        let mut state = app.state.lock().unwrap_or_else(|error| error.into_inner());
        state.hat_audio_test = true;
    }
    app.hat_display_activity_ms.store(now_ms(), Ordering::SeqCst);
    let app = app.clone();
    std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(600));
        let result = std::process::Command::new("hat-audio-beep")
            .args(["--hz", "1000", "--millis", "500"])
            .output()
            .map_err(|error| format!("start hat-audio-beep: {error}"))
            .and_then(|output| {
                output.status.success().then_some(()).ok_or_else(|| {
                    format!(
                        "hat-audio-beep failed: {}",
                        String::from_utf8_lossy(&output.stderr).trim()
                    )
                })
            });
        std::thread::sleep(std::time::Duration::from_secs(1));
        app.state
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .hat_audio_test = false;
        app.hat_display_activity_ms.store(now_ms(), Ordering::SeqCst);
        match result {
            Ok(()) => eprintln!("HAT audio test completed"),
            Err(error) => eprintln!("HAT audio test failed: {error}"),
        }
    });
    (202, json!({"hat_audio_test":true,"message":"Watch the HAT and listen for the warbling alert"}))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct HatAudioVolumeReq {
    percent: u8,
}

pub(crate) fn get_audio_volume(app: &App) -> (u16, Value) {
    if !app.hat_audio_output {
        return (503, json!({"error":"HAT_AUDIO_OUTPUT is disabled"}));
    }
    match read_audio_volume() {
        Ok(raw) => (200, audio_volume_json(raw)),
        Err(error) => (503, json!({"error":error})),
    }
}

pub(crate) fn set_audio_volume(app: &Arc<App>, body: &str) -> (u16, Value) {
    if !app.hat_audio_output {
        return (503, json!({"error":"HAT_AUDIO_OUTPUT is disabled"}));
    }
    if let Err(result) = test_is_available(app) {
        return result;
    }
    let request: HatAudioVolumeReq = match serde_json::from_str(body) {
        Ok(request) => request,
        Err(error) => return (400, json!({"error":error.to_string()})),
    };
    if request.percent > 100 {
        return (400, json!({"error":"percent must be 0..=100"}));
    }
    let raw = audio_volume_raw(request.percent);
    let rendered = format!("{raw},{raw}");
    match std::process::Command::new("amixer")
        .args([
            "-c",
            "wm8960soundcard",
            "cset",
            "name=Speaker Playback Volume",
            &rendered,
        ])
        .output()
        .map_err(|error| format!("set HAT speaker volume: {error}"))
        .and_then(|output| {
            output.status.success().then_some(()).ok_or_else(|| {
                format!(
                    "set HAT speaker volume failed: {}",
                    String::from_utf8_lossy(&output.stderr).trim()
                )
            })
        }) {
        Ok(()) => (200, audio_volume_json(raw)),
        Err(error) => (503, json!({"error":error})),
    }
}

fn read_audio_volume() -> Result<u8, String> {
    let output = std::process::Command::new("amixer")
        .args([
            "-c",
            "wm8960soundcard",
            "cget",
            "name=Speaker Playback Volume",
        ])
        .output()
        .map_err(|error| format!("read HAT speaker volume: {error}"))?;
    if !output.status.success() {
        return Err(format!(
            "read HAT speaker volume failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    parse_audio_volume(&String::from_utf8_lossy(&output.stdout))
}

fn parse_audio_volume(output: &str) -> Result<u8, String> {
    let values = output
        .lines()
        .find_map(|line| line.trim().strip_prefix(": values="))
        .ok_or("HAT speaker volume response is missing values")?;
    let channels = values
        .split(',')
        .map(|value| value.trim().parse::<u8>())
        .collect::<Result<Vec<_>, _>>()
        .map_err(|_| "HAT speaker volume response is invalid")?;
    if channels.len() != 2 || channels[0] != channels[1] || channels[0] > HAT_SPEAKER_RAW_MAX {
        return Err("HAT speaker channels are out of range or disagree".into());
    }
    Ok(channels[0])
}

fn audio_volume_raw(percent: u8) -> u8 {
    ((u16::from(percent) * u16::from(HAT_SPEAKER_RAW_MAX) + 50) / 100) as u8
}

fn audio_volume_percent(raw: u8) -> u8 {
    ((u16::from(raw) * 100 + u16::from(HAT_SPEAKER_RAW_MAX) / 2)
        / u16::from(HAT_SPEAKER_RAW_MAX)) as u8
}

fn audio_volume_json(raw: u8) -> Value {
    json!({
        "percent": audio_volume_percent(raw),
        "raw": raw,
        "maximum_raw": HAT_SPEAKER_RAW_MAX
    })
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct HatFeedbackReq {
    test: String,
    result: String,
    #[serde(default)]
    comment: String,
}

pub(crate) fn submit_feedback(app: &Arc<App>, body: &str) -> (u16, Value) {
    let request: HatFeedbackReq = match serde_json::from_str(body) {
        Ok(request) => request,
        Err(error) => return (400, json!({"error":error.to_string()})),
    };
    if !matches!(
        request.test.as_str(),
        "display" | "led-red" | "led-green" | "led-blue" | "led-off" | "microphone" | "audio"
    ) {
        return (400, json!({"error":"unknown HAT test"}));
    }
    if !matches!(request.result.as_str(), "pass" | "deviation" | "fail") {
        return (400, json!({"error":"result must be pass, deviation or fail"}));
    }
    if request.result != "pass" && request.comment.trim().is_empty() {
        return (400, json!({"error":"deviation and fail require a comment"}));
    }
    let entry = json!({
        "event":"hat_test_feedback",
        "test":request.test,
        "result":request.result,
        "comment":request.comment.trim(),
        "mode":mode(app)["mode"],
        "at":now()
    });
    log(app, entry.clone());
    (201, entry)
}

pub(crate) fn feedback(app: &App, limit: usize) -> Vec<Value> {
    read_log(app)
        .into_iter()
        .filter(|entry| entry["event"] == "hat_test_feedback")
        .rev()
        .take(limit)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect()
}

fn test_is_available(app: &Arc<App>) -> Result<(), (u16, Value)> {
    let state = app.state.lock().unwrap_or_else(|error| error.into_inner());
    if state.workflow.running() || !state.workflow.idle() {
        return Err((409, json!({"error":"finish or stop the active laser attempt before HAT tests"})));
    }
    if state.hat_audio_test
        || state.hat_microphone_test
        || state.hat_display_test
        || state.hat_led_test.is_some()
    {
        return Err((409, json!({"error":"another HAT test is active"})));
    }
    if app.hat_recording.lock().unwrap_or_else(|error| error.into_inner()).busy() {
        return Err((409, json!({"error":"wait for the HAT run recording to finish"})));
    }
    Ok(())
}

pub(crate) fn run_display_test(app: &Arc<App>) -> (u16, Value) {
    if !app.hat_display_available.load(Ordering::SeqCst) {
        return (503, json!({"error":"HAT_DISPLAY is disabled"}));
    }
    if let Err(result) = test_is_available(app) {
        return result;
    }
    app.state.lock().unwrap_or_else(|error| error.into_inner()).hat_display_test = true;
    app.hat_display_activity_ms.store(now_ms(), Ordering::SeqCst);
    let app = app.clone();
    std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_secs(4));
        app.state.lock().unwrap_or_else(|error| error.into_inner()).hat_display_test = false;
        app.hat_display_activity_ms.store(now_ms(), Ordering::SeqCst);
    });
    (202, json!({"hat_display_test":true,"message":"Watch the HAT display test pattern"}))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct HatLedTestReq {
    color: String,
}

pub(crate) fn run_led_test(app: &Arc<App>, body: &str) -> (u16, Value) {
    if !app.hat_display_available.load(Ordering::SeqCst) {
        return (503, json!({"error":"HAT_DISPLAY is disabled"}));
    }
    let request: HatLedTestReq = match serde_json::from_str(body) {
        Ok(request) => request,
        Err(error) => return (400, json!({"error":error.to_string()})),
    };
    let color = match request.color.as_str() {
        "red" => Rgb { red: true, green: false, blue: false },
        "green" => Rgb { red: false, green: true, blue: false },
        "blue" => Rgb { red: false, green: false, blue: true },
        "off" => Rgb { red: false, green: false, blue: false },
        _ => return (400, json!({"error":"color must be red, green, blue or off"})),
    };
    if let Err(result) = test_is_available(app) {
        return result;
    }
    app.state.lock().unwrap_or_else(|error| error.into_inner()).hat_led_test = Some(color);
    let app = app.clone();
    std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_secs(4));
        app.state.lock().unwrap_or_else(|error| error.into_inner()).hat_led_test = None;
    });
    (202, json!({"color":request.color,"message":"Observe the RGB status LED"}))
}

pub(crate) fn run_microphone_test(app: &Arc<App>) -> (u16, Value) {
    if !app.hat_audio_input {
        return (503, json!({"error":"HAT_AUDIO_INPUT is disabled"}));
    }
    if let Err(result) = test_is_available(app) {
        return result;
    }
    {
        let mut state = app.state.lock().unwrap_or_else(|error| error.into_inner());
        state.hat_microphone_test = true;
        state.hat_microphone_recording = false;
        state.hat_microphone_wav = None;
        state.hat_microphone_wav_at = None;
        state.hat_microphone_result = None;
    }
    app.hat_display_activity_ms.store(now_ms(), Ordering::SeqCst);
    let app = app.clone();
    std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(1500));
        app.state
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .hat_microphone_recording = true;
        app.hat_display_activity_ms.store(now_ms(), Ordering::SeqCst);
        let capture_path = format!("/tmp/wainlux-hat-capture-{}.wav", now_ms());
        let result = std::process::Command::new("hat-audio-capture")
            .args(["--seconds", "3", "--keep", &capture_path])
            .output()
            .map_err(|error| format!("start hat-audio-capture: {error}"))
            .and_then(|output| {
                if output.status.success() {
                    Ok(output)
                } else {
                    Err(format!(
                        "hat-audio-capture failed: {}",
                        String::from_utf8_lossy(&output.stderr).trim()
                    ))
                }
            });
        let wav = if result.is_ok() {
            std::fs::read(&capture_path).map_err(|error| error.to_string()).ok()
        } else {
            None
        };
        let _ = std::fs::remove_file(&capture_path);
        let mut state = app.state.lock().unwrap_or_else(|error| error.into_inner());
        state.hat_microphone_test = false;
        state.hat_microphone_recording = false;
        let captured_at = now();
        state.hat_microphone_result = Some(match &result {
            Ok(output) => parse_microphone_summary(&String::from_utf8_lossy(&output.stdout)),
            Err(error) => json!({"ok":false,"error":error}),
        });
        if let Some(Ok(wav)) = wav.map(|wav| hat_display::browser_wav(&wav)) {
            if wav.len() <= 1_000_000 {
                state.hat_microphone_wav = Some(wav);
                state.hat_microphone_wav_at = Some(captured_at);
            }
        }
        drop(state);
        app.hat_display_activity_ms.store(now_ms(), Ordering::SeqCst);
        match result {
            Ok(output) => eprintln!(
                "HAT microphone test completed: {}",
                String::from_utf8_lossy(&output.stdout).trim().replace('\n', "; ")
            ),
            Err(error) => eprintln!("HAT microphone test failed: {error}"),
        }
        let cleanup_app = app.clone();
        std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_secs(60));
            let mut state = cleanup_app
                .state
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            if state.hat_microphone_wav_at == Some(captured_at) {
                state.hat_microphone_wav = None;
                state.hat_microphone_wav_at = None;
            }
        });
    });
    (202, json!({"hat_microphone_test":true,"message":"Watch SPEAK NOW and speak for three seconds after the prompt; playback will be available afterward"}))
}

fn parse_microphone_summary(output: &str) -> Value {
    let mut capture = json!({"ok":true,"channels_summary":[]});
    for line in output.lines() {
        if line.starts_with("capture:") {
            for field in line.split_whitespace() {
                if let Some((key, value)) = field.split_once('=') {
                    if ["channels", "rate", "bits", "frames", "bytes"].contains(&key) {
                        if let Ok(number) = value.parse::<u64>() {
                            capture[key] = json!(number);
                        }
                    }
                }
            }
        } else if line.starts_with("channel=") {
            let mut channel = json!({});
            for field in line.split_whitespace() {
                if let Some((key, value)) = field.split_once('=') {
                    match key {
                        "channel" | "peak" => {
                            if let Ok(number) = value.parse::<u64>() {
                                channel[key] = json!(number);
                            }
                        }
                        "rms" | "settled_rms" => {
                            if let Ok(number) = value.parse::<f64>() {
                                channel[key] = json!(number);
                            }
                        }
                        "nonzero" => {
                            if let Some((count, frames)) = value.split_once('/') {
                                channel["nonzero"] = json!(count.parse::<u64>().unwrap_or(0));
                                channel["frames"] = json!(frames.parse::<u64>().unwrap_or(0));
                            }
                        }
                        _ => {}
                    }
                }
            }
            capture["channels_summary"].as_array_mut().unwrap().push(channel);
        }
    }
    capture
}

pub(crate) fn microphone_recording(app: &Arc<App>, req: Request) {
    let state = app.state.lock().unwrap_or_else(|error| error.into_inner());
    if state.hat_microphone_wav_at.is_some_and(|at| now().saturating_sub(at) >= 60) {
        drop(state);
        clear_microphone_recording(app);
        respond_json(req, 410, json!({"error":"HAT microphone sample expired"}));
        return;
    }
    let Some(wav) = state.hat_microphone_wav.as_ref() else {
        drop(state);
        respond_json(req, 404, json!({"error":"no HAT microphone sample is available"}));
        return;
    };
    let audio = Header::from_bytes("Content-Type", "audio/wav").unwrap();
    let cache = Header::from_bytes("Cache-Control", "no-store").unwrap();
    let _ = req.respond(Response::from_data(wav.clone()).with_header(audio).with_header(cache));
}

pub(crate) fn clear_microphone_recording(app: &Arc<App>) -> (u16, Value) {
    let mut state = app.state.lock().unwrap_or_else(|error| error.into_inner());
    if state.hat_microphone_test {
        return (409, json!({"error":"wait for the microphone test to finish"}));
    }
    state.hat_microphone_wav = None;
    state.hat_microphone_wav_at = None;
    (200, json!({"cleared":true}))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn running_always_selects_the_warning_scene() {
        assert_eq!(
            hat_state("running", true, false, false, false, false, false, Some(42), None),
            HatState::Operating { mode: HatMode::Real, percent: Some(42) }
        );
    }

    #[test]
    fn mode_review_pending_and_verdict_select_the_expected_screens() {
        assert_eq!(hat_state("idle", false, false, false, false, false, false, None, None), HatState::Ready { mode: HatMode::Simulator });
        assert_eq!(hat_state("idle", true, true, false, false, false, false, None, None), HatState::ReviewLoaded { mode: HatMode::Real });
        assert_eq!(hat_state("planned", false, true, false, false, false, false, None, None), HatState::BurnPending { mode: HatMode::Simulator });
        assert_eq!(hat_state("awaiting_verdict", true, true, false, false, false, false, None, Some(true)), HatState::ReviewLoaded { mode: HatMode::Real });
        assert_eq!(hat_state("awaiting_verdict", true, true, false, false, false, false, None, Some(false)), HatState::Stopped { mode: HatMode::Real });
        assert_eq!(hat_state("idle", true, true, true, false, false, false, None, None), HatState::AudioTest { mode: HatMode::Real });
        assert_eq!(hat_state("idle", true, false, false, true, true, false, None, None), HatState::MicrophoneTest { mode: HatMode::Real, recording: true });
        assert_eq!(hat_state("idle", true, false, false, false, false, true, None, None), HatState::DisplayTest { mode: HatMode::Real });
    }

    #[test]
    fn inactivity_turns_off_idle_display_but_not_an_operating_warning() {
        let ready = HatState::Ready { mode: HatMode::Simulator };
        assert!(hat_backlight_enabled(ready, 299, 300));
        assert!(!hat_backlight_enabled(ready, 300, 300));
        assert!(hat_backlight_enabled(HatState::Operating { mode: HatMode::Real, percent: None }, 86_400, 300));
    }

    #[test]
    fn microphone_summary_preserves_both_channels() {
        let summary = parse_microphone_summary(
            "capture: device=hw:CARD=wm8960soundcard,DEV=0 channels=2 rate=16000 bits=32 frames=8 bytes=64\n\
             channel=0 peak=15 rms=4.5 nonzero=8/8\n\
             channel=1 peak=19 rms=5.5 settled_rms=3.5 nonzero=7/8",
        );
        assert_eq!(summary["channels"], 2);
        assert_eq!(summary["channels_summary"][0]["channel"], 0);
        assert_eq!(summary["channels_summary"][0]["nonzero"], 8);
        assert_eq!(summary["channels_summary"][1]["peak"], 19);
        assert_eq!(summary["channels_summary"][1]["settled_rms"], 3.5);
        assert_eq!(summary["channels_summary"][1]["nonzero"], 7);
    }

    #[test]
    fn hat_audio_volume_maps_full_bounded_range() {
        assert_eq!(audio_volume_raw(0), 0);
        assert_eq!(audio_volume_raw(86), 109);
        assert_eq!(audio_volume_raw(100), HAT_SPEAKER_RAW_MAX);
        assert_eq!(audio_volume_percent(109), 86);
        assert_eq!(
            parse_audio_volume("numid=13,iface=MIXER,name='Speaker Playback Volume'\n  : values=109,109").unwrap(),
            109
        );
        assert!(parse_audio_volume(": values=109,108").is_err());
    }

    #[test]
    fn hat_diagnostic_overrides_missing_laser_display() {
        assert!(hat_offline_overrides_diagnostic("k6", "usb-missing", false));
        assert!(!hat_offline_overrides_diagnostic("k6", "usb-missing", true));
        assert!(!hat_offline_overrides_diagnostic("sim", "simulator", false));
    }
}

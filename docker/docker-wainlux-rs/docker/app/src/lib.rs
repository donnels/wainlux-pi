// Copyright (c) 2026 Sean Donnellan
//! Standalone laser service. Web UI and HTTP API. One machine, one job at a time.
//! Every attempt is logged: goal first, then what the software saw, then the operator's verdict.
//!
//! Complete method/path inventory: app/openapi.yaml and the API guide in README.adoc.

pub mod job;
pub mod assets;
pub mod ladder;
pub mod materials;
pub mod test_catalog;
pub mod templates;
mod audio;
mod trace;
mod workflow;
mod prepared;

use job::JobReq;
use base64::Engine;
use hat_display::{hardware::St7789, Frame as HatFrame, Mode as HatMode, Rgb, State as HatState};
use ladder::{Params, Step};
use laser::{Info, Machine, Progress, ProgressPhase, Stop, TraceSink};
use materials::Material;
use trace::{create_trace_file, finalize_delivery, finalize_trace_file, job_toc, log, pending_deliveries, pending_verdicts, read_log, record_delivery_error, trace_window_file, write_trace_event, TraceFileState};
use workflow::{Attempt, AttemptRecord, Outcome, Target, VerdictStatus, Work, Workflow};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::fmt::Write as FmtWrite;
use std::io::Read;
use std::net::SocketAddr;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::sync::mpsc::{sync_channel, SyncSender};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Instant, SystemTime, UNIX_EPOCH};
use tiny_http::{Header, Method, Request, Response, Server};

const MAX_JSON_BODY_BYTES: usize = 1024 * 1024;
const HTTP_WORKERS: usize = 8;

pub struct Config {
    pub listen: String,
    pub data_dir: String,
    /// k6 or sim.
    pub driver: String,
    pub port_path: String,
    pub materials_path: String,
    pub templates_path: String,
    pub test_catalog_path: String,
    pub audio_analyzer_url: Option<String>,
    pub audio_analyzer_token: Option<String>,
    pub debug: bool,
    pub run_trace_max_bytes: usize,
    pub hat_audio_input: bool,
    pub hat_audio_output: bool,
    pub ups_health_url: Option<String>,
    pub hat_display: bool,
    pub hat_display_url: Option<String>,
    pub hat_display_off_secs: u64,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct HatMaintenanceReq {
    active: bool,
}

fn set_hat_maintenance(app: &Arc<App>, body: &str) -> (u16, Value) {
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

impl Config {
    pub fn from_env() -> Self {
        let env = |k: &str, d: &str| std::env::var(k).unwrap_or_else(|_| d.into());
        Config {
            listen: env("LISTEN", "0.0.0.0:8081"),
            data_dir: env("DATA_DIR", "data"),
            driver: env("MACHINE", "k6"),
            port_path: env("LASER_PORT", "/dev/ttyUSB0"),
            materials_path: env("MATERIALS", "materials.toml"),
            templates_path: env("USE_CASES", "use-cases"),
            test_catalog_path: env("TEST_CATALOG", "tests.toml"),
            audio_analyzer_url: std::env::var("AUDIO_ANALYZER_URL").ok().filter(|url| !url.trim().is_empty()),
            audio_analyzer_token: std::env::var("AUDIO_ANALYZER_TOKEN").ok().filter(|token| !token.is_empty()),
            debug: env("DEBUG", "true").eq_ignore_ascii_case("true"),
            run_trace_max_bytes: env("RUN_TRACE_MAX_BYTES", "4194304").parse().unwrap_or(4194304),
            hat_audio_input: env("HAT_AUDIO_INPUT", "false").eq_ignore_ascii_case("true"),
            hat_audio_output: env("HAT_AUDIO_OUTPUT", "false").eq_ignore_ascii_case("true"),
            ups_health_url: std::env::var("UPS_HEALTH_URL").ok().filter(|url| !url.trim().is_empty()),
            hat_display: env("HAT_DISPLAY", "false").eq_ignore_ascii_case("true"),
            hat_display_url: std::env::var("HAT_DISPLAY_URL").ok().filter(|url| !url.trim().is_empty()),
            hat_display_off_secs: env("HAT_DISPLAY_OFF_SECS", "300").parse().unwrap_or(300),
        }
    }
}

#[derive(Default)]
pub(crate) struct State {
    pub workflow: Workflow,
    pub progress: Option<Progress>,
    pub band_timings: Vec<Progress>,
    pub receive_trace: Option<Value>,
    pub review: Option<Review>,
    pub hat_audio_test: bool,
    pub hat_microphone_test: bool,
    pub hat_display_test: bool,
    pub hat_led_test: Option<Rgb>,
    pub hat_diagnostics_active_until_ms: Option<u64>,
    pub hat_microphone_wav: Option<Vec<u8>>,
    pub hat_microphone_wav_at: Option<u64>,
    pub hat_microphone_result: Option<Value>,
    pub power: Option<Value>,
    pub device: DeviceHealth,
}

#[derive(Clone, Debug, Default, Serialize)]
pub(crate) struct DeviceHealth {
    pub driver: String,
    pub port_path: String,
    pub usb_present: bool,
    pub laser_detected: bool,
    pub laser_version: Option<Vec<u8>>,
    pub checked_at_unix: u64,
    pub state: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Clone)]
pub(crate) struct Review {
    pub id: String,
    pub job: JobReq,
    pub stages: Vec<Arc<job::Stage>>,
    pub accepted: Vec<usize>,
    pub raster_generation_ms: u64,
}

pub(crate) struct App {
    pub driver: String,
    pub port_path: String,
    pub info: Info,
    pub simulated: AtomicBool,
    pub cancel_requested: AtomicBool,
    pub materials: Vec<Material>,
    pub templates: Vec<templates::Template>,
    pub test_catalog: Vec<test_catalog::TestDefinition>,
    pub log_path: String,
    pub jobs_dir: String,
    pub debug: bool,
    pub run_trace_max_bytes: usize,
    pub hat_audio_input: bool,
    pub hat_audio_output: bool,
    pub ups_health_url: Option<String>,
    pub hat_display: bool,
    pub hat_display_available: AtomicBool,
    pub audio_analyzer_url: Option<String>,
    pub audio_analyzer_token: Option<String>,
    pub state: Mutex<State>,
    pub analysis_locks: Mutex<HashMap<String, Arc<Mutex<()>>>>,
    pub hat_display_activity_ms: AtomicU64,
    pub executor: SyncSender<DeviceCommand>,
    pub stopper: Mutex<Option<Box<dyn Stop>>>,
    pub device_probe_gate: Mutex<()>,
}

pub(crate) enum DeviceCommand { Run(Attempt, Option<Arc<Mutex<TraceFileState>>>, bool), Reset(SyncSender<()>) }

/// The only place that names a driver.
fn driver_info(driver: &str) -> Result<Info, String> {
    match driver {
        "k6" => Ok(k6::info()),
        "sim" => Ok(laser::sim::info()),
        other => Err(format!("unknown MACHINE '{other}' (k6, sim)")),
    }
}

fn open(app: &App) -> laser::Result<Box<dyn Machine>> {
    if app.simulated.load(Ordering::SeqCst) {
        return Ok(Box::new(laser::sim::Sim::with_info(app.info.clone())));
    }
    match app.driver.as_str() {
        "k6" => k6::open(&app.port_path),
        _ => Ok(Box::new(laser::sim::Sim::default())),
    }
}

fn probe_device(app: &App) -> DeviceHealth {
    let _gate = app.device_probe_gate.lock().unwrap_or_else(|error| error.into_inner());
    if app.driver == "sim" {
        return DeviceHealth {
            driver: app.driver.clone(),
            port_path: app.port_path.clone(),
            usb_present: false,
            laser_detected: false,
            laser_version: None,
            checked_at_unix: now(),
            state: "simulator",
            error: None,
        };
    }
    let usb_present = std::path::Path::new(&app.port_path).exists();
    if !usb_present {
        return DeviceHealth {
            driver: app.driver.clone(),
            port_path: app.port_path.clone(),
            usb_present: false,
            laser_detected: false,
            laser_version: None,
            checked_at_unix: now(),
            state: "usb-missing",
            error: Some(format!("serial device {} is absent", app.port_path)),
        };
    }
    match k6::probe(&app.port_path) {
        Ok(version) => DeviceHealth {
            driver: app.driver.clone(),
            port_path: app.port_path.clone(),
            usb_present: true,
            laser_detected: true,
            laser_version: Some(vec![version.0, version.1, version.2]),
            checked_at_unix: now(),
            state: "ready",
            error: None,
        },
        Err(error) => DeviceHealth {
            driver: app.driver.clone(),
            port_path: app.port_path.clone(),
            usb_present: true,
            laser_detected: false,
            laser_version: None,
            checked_at_unix: now(),
            state: "laser-unresponsive",
            error: Some(error.to_string()),
        },
    }
}

pub(crate) fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

fn hat_state(
    phase: &str,
    real: bool,
    review_loaded: bool,
    audio_test: bool,
    microphone_test: bool,
    display_test: bool,
    percent: Option<u8>,
    outcome_ok: Option<bool>,
) -> HatState {
    let mode = if real { HatMode::Real } else { HatMode::Simulator };
    match phase {
        _ if audio_test => HatState::AudioTest { mode },
        _ if microphone_test => HatState::MicrophoneTest { mode },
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
    if app.driver == "k6" && state.device.state != "ready" {
        return HatState::Offline;
    }
    hat_state(
        state.workflow.phase(),
        !app.simulated.load(Ordering::SeqCst),
        state.review.is_some(),
        state.hat_audio_test,
        state.hat_microphone_test,
        state.hat_display_test,
        state.progress.and_then(|progress| progress.percent),
        state.workflow.outcome().map(|outcome| outcome.ok),
    )
}

fn current_hat_led(app: &App, state: HatState) -> Rgb {
    let state_lock = app.state.lock().unwrap_or_else(|error| error.into_inner());
    if let Some(test_led) = state_lock.hat_led_test {
        return test_led;
    }
    let diagnostics_active = state_lock
        .hat_diagnostics_active_until_ms
        .is_some_and(|expires| now_ms() < expires);
    if diagnostics_active && matches!(
        state,
        HatState::Ready { .. } | HatState::ReviewLoaded { .. } | HatState::BurnPending { .. }
    ) {
        Rgb { red: false, green: false, blue: false }
    } else {
        state.led()
    }
}

fn current_hat_led_blink(app: &App, state: HatState) -> bool {
    let state_lock = app.state.lock().unwrap_or_else(|error| error.into_inner());
    state_lock.hat_led_test.is_none() && state.blink_led()
}

fn hat_backlight_enabled(state: HatState, elapsed_secs: u64, off_secs: u64) -> bool {
    matches!(state, HatState::Operating { .. } | HatState::AudioTest { .. })
        || elapsed_secs < off_secs
}

fn start_hat_display(
    app: Arc<App>,
    url: String,
    off_secs: u64,
) -> Result<(), String> {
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

/// Millimetres to 0.01 for clients: hides f32 noise such as 12.4399995.
fn r2(mm: f32) -> f64 {
    (mm as f64 * 100.0).round() / 100.0
}

/// Start serving in the background. Returns the bound address.
pub fn serve(cfg: Config) -> Result<SocketAddr, String> {
    if cfg.hat_display && cfg.hat_display_off_secs == 0 {
        return Err("HAT_DISPLAY_OFF_SECS must be positive".into());
    }
    let hat_display_url = if cfg.hat_display {
        Some(
            cfg.hat_display_url
                .clone()
                .ok_or("HAT_DISPLAY=true requires HAT_DISPLAY_URL")?,
        )
    } else {
        None
    };
    let info = driver_info(&cfg.driver)?;
    let materials = materials::load(&cfg.materials_path)?;
    let templates = templates::load(&cfg.templates_path)?;
    let test_catalog = test_catalog::load(&cfg.test_catalog_path, &info)?;
    std::fs::create_dir_all(&cfg.data_dir).map_err(|e| format!("{}: {e}", cfg.data_dir))?;
    let server = Server::http(&cfg.listen).map_err(|e| format!("bind {}: {e}", cfg.listen))?;
    let addr = server.server_addr().to_ip().ok_or("not an IP listener")?;
    let (executor, commands) = sync_channel(1);
    let app = Arc::new(App {
        info,
        simulated: AtomicBool::new(true),
        cancel_requested: AtomicBool::new(false),
        materials,
        templates,
        test_catalog,
        driver: cfg.driver,
        port_path: cfg.port_path,
        log_path: format!("{}/runs.jsonl", cfg.data_dir),
        jobs_dir: format!("{}/jobs", cfg.data_dir),
        debug: cfg.debug,
        run_trace_max_bytes: cfg.run_trace_max_bytes.max(1024),
        hat_audio_input: cfg.hat_audio_input,
        hat_audio_output: cfg.hat_audio_output,
        ups_health_url: cfg.ups_health_url,
        hat_display: cfg.hat_display,
        hat_display_available: AtomicBool::new(false),
        audio_analyzer_url: cfg.audio_analyzer_url,
        audio_analyzer_token: cfg.audio_analyzer_token,
        state: Mutex::new(State::default()),
        analysis_locks: Mutex::new(HashMap::new()),
        hat_display_activity_ms: AtomicU64::new(now_ms()),
        executor,
        stopper: Mutex::new(None),
        device_probe_gate: Mutex::new(()),
    });
    {
        let status = probe_device(&app);
        eprintln!("K6 health: {} (USB={}, version={:?}){}",
            status.state,
            status.usb_present,
            status.laser_version,
            status.error.as_deref().map(|error| format!(": {error}")).unwrap_or_default());
        app.state.lock().unwrap_or_else(|error| error.into_inner()).device = status;
    }
    let worker_app = app.clone();
    std::thread::spawn(move || {
        let mut machine = None;
        for command in commands {
            match command {
                DeviceCommand::Reset(done) => {
                    machine = None;
                    *worker_app.stopper.lock().unwrap_or_else(|error| error.into_inner()) = None;
                    let _ = done.send(());
                }
                DeviceCommand::Run(attempt, trace_sink, trace_raster) => {
                    let started = now();
                    let operation_started = Instant::now();
                    let _device_probe_guard = worker_app.device_probe_gate.lock()
                        .unwrap_or_else(|error| error.into_inner());
                    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| execute(&worker_app, &attempt.work, &mut machine, trace_sink.clone(), trace_raster)))
                        .unwrap_or_else(|_| Err("execution panicked; confirm physical rest before further work".into()));
                    if result.is_err() {
                        machine = None;
                        *worker_app.stopper.lock().unwrap_or_else(|error| error.into_inner()) = None;
                    }
                    let (timings, mut receive_trace) = {
                        let state = worker_app.state.lock().unwrap();
                        (state.band_timings.iter().copied().map(progress_json).collect(), state.receive_trace.clone())
                    };
                    if let Some(writer) = &trace_sink {
                        let summary = finalize_trace_file(&worker_app, &attempt.record.id, writer, receive_trace.unwrap_or(Value::Null), result.is_ok(), trace_raster);
                        worker_app.state.lock().unwrap().receive_trace = Some(summary.clone());
                        receive_trace = Some(summary);
                    }
                    let receive_trace = receive_trace;
                    let outcome = Outcome { ok:result.is_ok(), saw:match result { Ok(message) | Err(message) => message }, started, ended:now(), elapsed_ms:operation_started.elapsed().as_millis() as u64, band_timings:timings, receive_trace };
                    let ran_event = json!({"event":"ran","attempt":attempt.record,"outcome":outcome});
                    log(&worker_app, ran_event.clone());
                    let attempt_dir = format!("{}/{}", worker_app.jobs_dir, attempt.record.id);
                    let _ = std::fs::create_dir_all(&attempt_dir);
                    let _ = std::fs::write(format!("{attempt_dir}/run.json"), ran_event.to_string());
                    let delivery_status = if worker_app.audio_analyzer_url.is_some() && worker_app.audio_analyzer_token.is_some() { "pending" } else { "not_configured" };
                    let _ = std::fs::write(format!("{attempt_dir}/delivery.json"), json!({"status":delivery_status}).to_string());
                    if let Err(error) = worker_app.state.lock().unwrap().workflow.finish(&attempt.record.id, outcome) { eprintln!("workflow completion rejected: {error}"); }
                    if worker_app.audio_analyzer_url.is_some() && worker_app.audio_analyzer_token.is_some() {
                        let analysis_app = worker_app.clone();
                        let attempt_id = attempt.record.id.clone();
                        std::thread::spawn(move || {
                            match audio::analyze_run_log(&analysis_app, &attempt_id) {
                                Ok(_) => finalize_delivery(&analysis_app, &attempt_id),
                                Err((_, error)) => record_delivery_error(&analysis_app, &attempt_id, error),
                            }
                        });
                    }
                }
            }
        }
    });
    let power_app = app.clone();
    std::thread::spawn(move || loop {
        let status = match power_app.ups_health_url.as_deref() {
            Some(url) => ureq::get(url)
                .timeout(std::time::Duration::from_secs(3))
                .call()
                .map_err(|error| error.to_string())
                .and_then(|response| response.into_string().map_err(|error| error.to_string()))
                .and_then(|body| serde_json::from_str(&body).map_err(|error| error.to_string()))
                .unwrap_or_else(|error| json!({
                    "available":false,
                    "battery_percent":null,
                    "battery_voltage_v":null,
                    "external_power":null,
                    "error":error,
                    "note":"Pi host power-health API is unavailable"
                })),
            None => json!({
                "available":false,
                "battery_percent":null,
                "battery_voltage_v":null,
                "external_power":null,
                "note":"UPS_HEALTH_URL is not configured"
            }),
        };
        power_app.state.lock().unwrap_or_else(|error| error.into_inner()).power = Some(status);
        std::thread::sleep(std::time::Duration::from_secs(10));
    });
    let device_app = app.clone();
    std::thread::spawn(move || loop {
        let (running, previous) = {
            let state = device_app.state.lock()
                .unwrap_or_else(|error| error.into_inner());
            (state.workflow.running(), state.device.clone())
        };
        if running {
            if device_app.driver != "sim"
                && !std::path::Path::new(&device_app.port_path).exists()
            {
                let status = DeviceHealth {
                    usb_present: false,
                    laser_detected: false,
                    laser_version: None,
                    checked_at_unix: now(),
                    state: "usb-missing",
                    error: Some(format!("serial device {} disappeared", device_app.port_path)),
                    ..previous
                };
                device_app.simulated.store(true, Ordering::SeqCst);
                device_app.cancel_requested.store(true, Ordering::SeqCst);
                device_app.state.lock()
                    .unwrap_or_else(|error| error.into_inner())
                    .device = status;
            }
            std::thread::sleep(std::time::Duration::from_secs(1));
            continue;
        }
        let status = probe_device(&device_app);
        if !status.laser_detected
            && !device_app.simulated.load(Ordering::SeqCst)
        {
            device_app.simulated.store(true, Ordering::SeqCst);
            device_app.cancel_requested.store(true, Ordering::SeqCst);
            log(&device_app, json!({
                "event":"mode",
                "mode":"simulator",
                "reason":"K6 laser lost during health check",
                "device":status.clone(),
                "at":now()
            }));
        }
        if previous.state != status.state
            || previous.usb_present != status.usb_present
            || previous.laser_version != status.laser_version
        {
            eprintln!("K6 health: {} (USB={}, version={:?}){}",
                status.state,
                status.usb_present,
                status.laser_version,
                status.error.as_deref().map(|error| format!(": {error}")).unwrap_or_default());
            log(&device_app, json!({"event":"device_health","device":status.clone(),"at":now()}));
        }
        device_app.state.lock().unwrap_or_else(|error| error.into_inner()).device = status;
        std::thread::sleep(std::time::Duration::from_secs(10));
    });
    if let Some(url) = hat_display_url {
        if let Err(error) = start_hat_display(
            app.clone(),
            url,
            cfg.hat_display_off_secs,
        ) {
            eprintln!("optional LAFVIN HAT unavailable; continuing without it: {error}");
        } else {
            app.hat_display_available.store(true, Ordering::SeqCst);
        }
    }
    let retry_app = app.clone();
    std::thread::spawn(move || loop {
        std::thread::sleep(std::time::Duration::from_secs(30));
        if retry_app.audio_analyzer_url.is_none() || retry_app.audio_analyzer_token.is_none() {
            continue;
        }
        for attempt_id in pending_deliveries(&retry_app) {
            match audio::analyze_run_log(&retry_app, &attempt_id) {
                Ok(_) => finalize_delivery(&retry_app, &attempt_id),
                Err((_, error)) => record_delivery_error(&retry_app, &attempt_id, error),
            }
        }
    });
    eprintln!("{} on {}, http://{addr}, log {}", app.info.model, app.port_path, app.log_path);
    let server = Arc::new(server);
    for _ in 0..HTTP_WORKERS {
        let server = server.clone();
        let app = app.clone();
        std::thread::spawn(move || {
            while let Ok(req) = server.recv() {
                handle(&app, req);
            }
        });
    }
    Ok(addr)
}

fn read_body(req: &mut Request, max_bytes: usize) -> Result<String, (u16, &'static str)> {
    let mut bytes = Vec::new();
    req.as_reader()
        .take((max_bytes + 1) as u64)
        .read_to_end(&mut bytes)
        .map_err(|_| (400, "could not read request body"))?;
    if bytes.len() > max_bytes {
        return Err((413, "request body too large"));
    }
    String::from_utf8(bytes).map_err(|_| (400, "request body must be valid UTF-8"))
}

fn handle(app: &Arc<App>, mut req: Request) {
    if req.method() == &Method::Get && req.url() == "/api/hat/microphone-test.wav" {
        hat_microphone_recording(app, req);
        return;
    }
    if req.method() != &Method::Get
        || (req.url() != "/api/state" && req.url() != "/api/health")
    {
        app.hat_display_activity_ms.store(now_ms(), Ordering::SeqCst);
    }
    if req.method() == &Method::Post {
        if let Some(attempt_id) = req.url().strip_prefix("/api/audio-analyses/").and_then(|path| path.strip_suffix("/delete")).map(str::to_owned) {
            match audio::delete_analysis_artifacts(app, &attempt_id) {
                Ok(value) => respond_json(req, 200, value),
                Err((status, error)) => respond_json(req, status, json!({"error": error})),
            }
            return;
        }
        if let Some(attempt_id) = req.url().strip_prefix("/api/audio-analyses/").and_then(|path| path.strip_suffix("/pin")).map(str::to_owned) {
            let body = match read_body(&mut req, MAX_JSON_BODY_BYTES) {
                Ok(body) => body,
                Err((status, error)) => { respond_json(req, status, json!({"error": error})); return; }
            };
            match audio::set_analysis_pin(app, &attempt_id, &body) {
                Ok(value) => respond_json(req, 200, value),
                Err((status, error)) => respond_json(req, status, json!({"error": error})),
            }
            return;
        }
        if let Some(attempt_id) = req.url().strip_prefix("/api/audio-analyses/").and_then(|path| path.strip_suffix("/report")).map(str::to_owned) {
            match audio::analyze_run_log(app, &attempt_id) {
                Ok(result) => respond_json(req, 200, result),
                Err((status, error)) => respond_json(req, status, json!({"error": error})),
            }
            return;
        }
    }
    if req.method() == &Method::Get && req.url() == "/api/audio-analyses/availability" {
        audio::audio_analyzer_availability(app, req);
        return;
    }
    if req.method() == &Method::Post && req.url() == "/api/audio-analyses" {
        audio::upload_audio(app, req);
        return;
    }
    if req.method() == &Method::Get {
        let url = req.url().to_string();
        if url == "/api/audio-analyses/retention" {
            match audio::analysis_storage_summary(app) {
                Ok(value) => respond_json(req, 200, value),
                Err((status, error)) => respond_json(req, status, json!({"error": error})),
            }
            return;
        }
        if let Some(query) = url.strip_prefix("/api/jobs/toc") {
            let limit = query.strip_prefix("?limit=").and_then(|value| value.parse::<usize>().ok()).unwrap_or(10).clamp(1, 50);
            respond_json(req, 200, json!({"jobs": job_toc(app, limit)}));
            return;
        }
        if let Some(query) = url.strip_prefix("/api/log?") {
            let cursor = query.split('&').find_map(|part| part.strip_prefix("cursor=").and_then(|value| value.parse::<usize>().ok())).unwrap_or(0);
            let limit = query.split('&').find_map(|part| part.strip_prefix("limit=").and_then(|value| value.parse::<usize>().ok())).unwrap_or(100).clamp(1, 500);
            let entries = read_log(app);
            let start = cursor.min(entries.len());
            let end = (start + limit).min(entries.len());
            respond_json(req, 200, json!({"events": &entries[start..end], "next_cursor": end, "has_more": end < entries.len()}));
            return;
        }
        if let Some(attempt_id) = url.strip_prefix("/api/audio-analyses/").and_then(|path| path.strip_suffix("/metadata")) {
            if !valid_attempt_id(attempt_id) { respond_json(req, 400, json!({"error": "invalid attempt ID"})); return; }
            let entries = read_log(app);
            let start = entries.iter().rposition(|entry| entry["event"] == "artifact_deleted" && entry["attempt_id"] == attempt_id).map_or(0, |index| index + 1);
            let result = entries.iter().skip(start).rev().find(|entry| entry["event"] == "audio_analysis" && entry["attempt_id"] == attempt_id).cloned().unwrap_or(Value::Null);
            respond_json(req, 200, json!({"attempt_id": attempt_id, "analysis": result}));
            return;
        }
        if let Some((attempt_id, suffix)) = url.strip_prefix("/api/jobs/").and_then(|path| path.split_once("/trace/")) {
            let (side, query) = suffix.split_once('?').map_or((suffix, ""), |(side, query)| (side, query));
            if side == "head" || side == "tail" {
                let count = query.strip_prefix("count=").and_then(|value| value.parse::<usize>().ok()).unwrap_or(30).clamp(1, 100);
                match trace_window_file(app, attempt_id, count, side) {
                    Ok(value) => respond_json(req, 200, value),
                    Err((status, error)) => respond_json(req, status, json!({"error": error})),
                }
                return;
            }
        }
        if let Some(attempt_id) = url.strip_prefix("/api/audio-analyses/").and_then(|path| path.strip_suffix("/retention")) {
            match audio::analysis_retention(app, attempt_id) {
                Ok(value) => respond_json(req, 200, value),
                Err((status, error)) => respond_json(req, status, json!({"error": error})),
            }
            return;
        }
        if let Some(attempt_id) = url.strip_prefix("/audio-upload/") {
            audio::audio_upload_page(app, req, attempt_id.to_string());
            return;
        }
        if let Some(attempt_id) = url.strip_prefix("/api/audio-analyses/").and_then(|path| path.strip_suffix("/upload-qr.svg")) {
            audio::audio_upload_qr(app, req, attempt_id.to_string());
            return;
        }
        if let Some(attempt_id) = url.strip_prefix("/api/audio-analyses/").and_then(|path| path.strip_suffix("/report")) {
            audio::get_audio_report(app, req, attempt_id.to_string());
            return;
        }
    }
    let body = match read_body(&mut req, MAX_JSON_BODY_BYTES) {
        Ok(body) => body,
        Err((status, error)) => { respond_json(req, status, json!({"error": error})); return; }
    };
    let (code, out) = match (req.method(), req.url()) {
        (Method::Get, "/examples/audio-analysis") => {
            let html = Header::from_bytes("Content-Type", "text/html; charset=utf-8").unwrap();
            let cache = Header::from_bytes("Cache-Control", "public, max-age=3600").unwrap();
            let csp = Header::from_bytes("Content-Security-Policy", audio::REPORT_CSP).unwrap();
            let _ = req.respond(Response::from_string(include_str!("../assets/audio-analysis-example.html")).with_header(html).with_header(cache).with_header(csp));
            return;
        }
        (Method::Get, "/api") => {
            let content_type = Header::from_bytes("Content-Type", "text/plain; charset=utf-8").unwrap();
            let _ = req.respond(Response::from_string(include_str!("../api.adoc")).with_header(content_type));
            return;
        }
        (Method::Get, "/openapi.yaml") => {
            let content_type = Header::from_bytes("Content-Type", "application/yaml; charset=utf-8").unwrap();
            let _ = req.respond(Response::from_string(include_str!("../openapi.yaml")).with_header(content_type));
            return;
        }
        (Method::Get, "/docs") | (Method::Get, "/docs/") => {
            let content_type = Header::from_bytes("Content-Type", "text/html; charset=utf-8").unwrap();
            let _ = req.respond(Response::from_string(include_str!("../swagger.html")).with_header(content_type));
            return;
        }
        (Method::Get, "/docs/swagger-ui.css") => {
            let content_type = Header::from_bytes("Content-Type", "text/css; charset=utf-8").unwrap();
            let _ = req.respond(Response::from_data(include_bytes!("../assets/swagger-ui/swagger-ui.css").to_vec()).with_header(content_type));
            return;
        }
        (Method::Get, "/docs/swagger-ui-bundle.js") => {
            let content_type = Header::from_bytes("Content-Type", "text/javascript; charset=utf-8").unwrap();
            let _ = req.respond(Response::from_data(include_bytes!("../assets/swagger-ui/swagger-ui-bundle.js").to_vec()).with_header(content_type));
            return;
        }
        (Method::Get, "/docs/favicon-16x16.png") => {
            let content_type = Header::from_bytes("Content-Type", "image/png").unwrap();
            let _ = req.respond(Response::from_data(include_bytes!("../assets/swagger-ui/favicon-16x16.png").to_vec()).with_header(content_type));
            return;
        }
        (Method::Get, "/docs/favicon-32x32.png") => {
            let content_type = Header::from_bytes("Content-Type", "image/png").unwrap();
            let _ = req.respond(Response::from_data(include_bytes!("../assets/swagger-ui/favicon-32x32.png").to_vec()).with_header(content_type));
            return;
        }
        (Method::Get, "/assets/vsr-logo.png") => {
            let content_type = Header::from_bytes("Content-Type", "image/png").unwrap();
            let _ = req.respond(Response::from_data(include_bytes!("../assets/vsr-logo.png").to_vec()).with_header(content_type));
            return;
        }
        (Method::Get, "/assets/laser-favicon-16.png") => {
            serve_asset(req, include_bytes!("../assets/laser-favicon-16.png"), "image/png");
            return;
        }
        (Method::Get, "/assets/laser-favicon-32.png") => {
            serve_asset(req, include_bytes!("../assets/laser-favicon-32.png"), "image/png");
            return;
        }
        (Method::Get, "/assets/laser-favicon-192.png") => {
            serve_asset(req, include_bytes!("../assets/laser-favicon-192.png"), "image/png");
            return;
        }
        (Method::Get, "/assets/laser-favicon-512.png") => {
            serve_asset(req, include_bytes!("../assets/laser-favicon-512.png"), "image/png");
            return;
        }
        (Method::Get, "/assets/laser-symbol.svg") => {
            let content_type = Header::from_bytes("Content-Type", "image/svg+xml").unwrap();
            let cache = Header::from_bytes("Cache-Control", "public, max-age=86400").unwrap();
            let _ = req.respond(Response::from_data(include_bytes!("../assets/laser-symbol.svg").to_vec()).with_header(content_type).with_header(cache));
            return;
        }
        (Method::Get, "/assets/iso-7010-m004.svg") => {
            let content_type = Header::from_bytes("Content-Type", "image/svg+xml").unwrap();
            let cache = Header::from_bytes("Cache-Control", "public, max-age=86400").unwrap();
            let _ = req.respond(Response::from_data(include_bytes!("../assets/iso-7010-m004.svg").to_vec()).with_header(content_type).with_header(cache));
            return;
        }
        (Method::Get, "/manifest.webmanifest") => {
            let content_type = Header::from_bytes("Content-Type", "application/manifest+json; charset=utf-8").unwrap();
            let _ = req.respond(Response::from_string(include_str!("../manifest.webmanifest")).with_header(content_type));
            return;
        }
        (Method::Get, "/") => {
            let html = Header::from_bytes("Content-Type", "text/html; charset=utf-8").unwrap();
            let _ = req.respond(Response::from_string(include_str!("ui.html")).with_header(html));
            return;
        }
        (Method::Get, "/api/machine") => (200, machine(&app.info)),
        (Method::Get, "/api/health") => (200, health(app)),
        (Method::Get, "/api/power") => (200, app.state.lock().unwrap_or_else(|error| error.into_inner()).power.clone().unwrap_or(json!({"available":false,"battery_percent":null,"battery_voltage_v":null,"external_power":null,"reason":"power probe has not completed"}))),
        (Method::Get, "/api/config") => (200, json!({"debug":app.debug,"hat_display":app.hat_display_available.load(Ordering::SeqCst),"hat_display_configured":app.hat_display,"hat_audio_input":app.hat_audio_input,"hat_audio_output":app.hat_audio_output})),
        (Method::Get, "/api/mode") => (200, mode(app)),
        (Method::Post, "/api/mode") => set_mode(app, &body),
        (Method::Post, "/api/hat/audio-test") => run_hat_audio_test(app),
        (Method::Post, "/api/hat/display-test") => run_hat_display_test(app),
        (Method::Post, "/api/hat/led-test") => run_hat_led_test(app, &body),
        (Method::Post, "/api/hat/microphone-test") => run_hat_microphone_test(app),
        (Method::Delete, "/api/hat/microphone-test") => clear_hat_microphone_recording(app),
        (Method::Post, "/api/hat/feedback") => submit_hat_feedback(app, &body),
        (Method::Get, "/api/hat/feedback") => (200, json!(hat_feedback(app, 50))),
        (Method::Post, "/api/hat/maintenance") => set_hat_maintenance(app, &body),
        (Method::Get, "/api/materials") => (200, materials_json(app)),
        (Method::Get, "/api/templates") => (200, json!(app.templates)),
        (Method::Get, "/api/assets") => (200, assets::catalogue()),
        (Method::Get, "/api/assets/tiger.png") => {
            let content_type = Header::from_bytes("Content-Type", "image/png").unwrap();
            let _ = req.respond(Response::from_data(assets::bytes("tiger").unwrap().to_vec()).with_header(content_type));
            return;
        }
        (Method::Get, "/api/steps") => (200, steps(app)),
        (Method::Get, "/api/state") => (200, state(app)),
        (Method::Delete, "/api/state") => clear_state(app),
        (Method::Get, "/api/attempt/preview") => active_preview(app),
        (Method::Get, "/api/log") => (200, json!(read_log(app))),
        (Method::Get, "/api/pending-verdicts") => (200, json!(pending_verdicts(app))),
        (Method::Post, "/api/jobs/preview") => preview(app, &body),
        (Method::Post, "/api/jobs/review") => submit_review(app, &body),
        (Method::Get, "/api/jobs/review") => current_review(app),
        (Method::Post, "/api/jobs/form") => edit_form(app, &body),
        (Method::Delete, "/api/jobs/review") => discard_review(app),
        (Method::Post, "/api/tests/preview") => test_preview(app, &body),
        (Method::Post, "/api/plan") => plan(app, &body),
        (Method::Post, "/api/run") => run(app, &body),
        (Method::Post, "/api/verdict") => verdict(app, &body),
        (Method::Post, "/api/stop") => stop(app),
        _ => (404, json!({"error": "not found"})),
    };
    let ct = Header::from_bytes("Content-Type", "application/json").unwrap();
    let cache = Header::from_bytes("Cache-Control", "no-store").unwrap();
    let _ = req.respond(Response::from_string(out.to_string()).with_status_code(code).with_header(ct).with_header(cache));
}

fn serve_asset(req: Request, bytes: &[u8], content_type: &str) {
    let content_type = Header::from_bytes("Content-Type", content_type).unwrap();
    let cache = Header::from_bytes("Cache-Control", "public, max-age=86400").unwrap();
    let _ = req.respond(Response::from_data(bytes.to_vec()).with_header(content_type).with_header(cache));
}

pub(crate) fn valid_attempt_id(attempt_id: &str) -> bool {
    !attempt_id.is_empty() && attempt_id.bytes().all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_')
}

pub(crate) fn request_header<'a>(req: &'a Request, name: &str) -> Option<&'a str> {
    req.headers().iter().find(|header| header.field.to_string().eq_ignore_ascii_case(name)).map(|header| header.value.as_str())
}

pub(crate) fn respond_json(req: Request, status: u16, value: Value) {
    let content_type = Header::from_bytes("Content-Type", "application/json; charset=utf-8").unwrap();
    let cache = Header::from_bytes("Cache-Control", "no-store").unwrap();
    let _ = req.respond(Response::from_string(value.to_string()).with_status_code(status).with_header(content_type).with_header(cache));
}

fn machine(i: &Info) -> Value {
    json!({
        "model": i.model,
        "px_per_mm": i.px_per_mm,
        "reach_mm": [i.reach_mm.0, i.reach_mm.1],
        "pointer": i.pointer,
        "frame": i.frame,
        "settings": i.settings.iter().map(|s| json!({
            "key": s.key, "label": s.label, "min": s.min, "max": s.max, "default": s.default, "note": s.note,
        })).collect::<Vec<_>>(),
    })
}

fn health(app: &App) -> Value {
    let device = app.state.lock().unwrap_or_else(|error| error.into_inner()).device.clone();
    json!({
        "status": if device.state == "ready" || device.state == "simulator" { "healthy" } else { "degraded" },
        "timestamp": now(),
        "model": app.info.model,
        "driver": app.driver,
        "simulated": app.simulated.load(Ordering::SeqCst),
        "port_path": app.port_path,
        "device": device,
    })
}

fn materials_json(app: &App) -> Value {
    json!(app.materials.iter().map(|m| json!({
        "material": m,
        "values": m.values(&app.info).map(|v| json!(v)).unwrap_or_else(|e| json!({"error": e})),
    })).collect::<Vec<_>>())
}

fn prepare_test(app: &App, test: &test_catalog::TestDefinition, mut params: Params, material: Option<&str>) -> Result<(Params, String), String> {
    if let Some(id) = material { materials::apply(&mut params.values, id, &app.materials, &app.info)?; }
    if let Some(x) = test.fixed_x_mm { params.x_mm = x; }
    if let Some(y) = test.fixed_y_mm { params.y_mm = y; }
    if let Some(size) = test.fixed_size_mm { params.size_mm = size; }
    params.power_values = test.power_values_for(&app.info).to_vec();
    if let Some(power) = params.power_values.first() {
        params.values.insert("power".into(), *power);
    }
    let goal = test.step.goal(&params, &app.info)?;
    Ok((params, goal))
}

fn steps(app: &App) -> Value {
    let p = Params::default();
    let definitions = app.test_catalog.iter()
        .filter(|test| test.step.supported(&app.info))
        .map(|test| {
            let goal = prepare_test(app, test, p.clone(), None).map(|(_, goal)| goal).unwrap_or_else(|error| error);
            json!({
                "step": test.step,
                "title": test.title,
                "goal": goal,
                "controls": test.controls,
                "settings": test.settings,
                "materials": test.materials,
                "requires_real": test.requires_real,
                "requires_analyzer": test.requires_analyzer,
                "requires_sync_marker": test.requires_sync_marker,
                "requires_recording_ack": test.requires_recording_ack,
                "stock_confirmation": test.stock_confirmation,
                "fixed_x_mm": test.fixed_x_mm,
                "fixed_y_mm": test.fixed_y_mm,
                "fixed_size_mm": test.fixed_size_mm,
                "power_values": test.power_values_for(&app.info),
            })
        })
        .collect::<Vec<_>>();
    json!({
        "machine": machine(&app.info),
        "defaults": p,
        "steps": definitions,
    })
}

fn state(app: &App) -> Value {
    let s = app.state.lock().unwrap();
    json!({"phase":s.workflow.phase(), "attempt": s.workflow.attempt().map(Attempt::view), "running": s.workflow.running(), "progress": s.progress.map(progress_json), "band_timings": s.band_timings.iter().copied().map(progress_json).collect::<Vec<_>>(), "receive_trace": s.receive_trace, "outcome": s.workflow.outcome(), "mode": mode_with_device(app, &s.device), "device": s.device, "review_id":s.review.as_ref().map(|review| &review.id), "accepted_stages":s.review.as_ref().map(|review| &review.accepted), "hat_audio_test":s.hat_audio_test, "hat_microphone_test":s.hat_microphone_test, "hat_microphone_result":s.hat_microphone_result, "hat_microphone_playback":s.hat_microphone_wav.is_some() && s.hat_microphone_wav_at.is_some_and(|at| now().saturating_sub(at) < 60), "hat_display_test":s.hat_display_test, "hat_maintenance":s.hat_diagnostics_active_until_ms.is_some_and(|expires| now_ms() < expires), "hat_led_test":s.hat_led_test.map(|rgb| json!({"red":rgb.red,"green":rgb.green,"blue":rgb.blue}))})
}

fn clear_state(app: &App) -> (u16, Value) {
    let mut state = app.state.lock().unwrap();
    if state.workflow.running() {
        return (409, json!({"error":"cannot clear Pi state while an attempt is running"}));
    }
    let attempt_id = state.workflow.attempt().map(|attempt| attempt.record.id.clone());
    if let Err(error) = reset_device(app) { return (503, json!({"error":error})); }
    let device = state.device.clone();
    *state = State::default();
    state.device = device;
    app.cancel_requested.store(false, Ordering::SeqCst);
    drop(state);
    log(app, json!({"event":"clear","attempt_id":attempt_id,"at":now()}));
    (200, json!({"cleared":true,"run_log_retained":true}))
}

fn progress_json(progress: Progress) -> Value {
    let phase = match progress.phase {
        ProgressPhase::Starting => "starting",
        ProgressPhase::Waiting => "waiting",
        ProgressPhase::ReportedComplete => "reported_complete",
        ProgressPhase::AssumedComplete => "assumed_complete",
    };
    json!({"phase":phase,"percent":progress.percent,"band":progress.band,"bands":progress.bands,"row_start":progress.row_start,"row_end":progress.row_end,"previous_assumed":progress.previous_assumed,"transfer_ms":progress.transfer_ms,"setup_ms":progress.setup_ms,"wait_ms":progress.wait_ms,"elapsed_ms":progress.elapsed_ms})
}

fn mode(app: &App) -> Value {
    let device = app.state.lock().unwrap_or_else(|error| error.into_inner()).device.clone();
    mode_with_device(app, &device)
}

fn mode_with_device(app: &App, device: &DeviceHealth) -> Value {
    let real = !app.simulated.load(Ordering::SeqCst);
    let real_available = app.driver != "sim"
        && (app.port_path.trim().is_empty() || device.laser_detected);
    json!({"real": real, "mode": if real { "real" } else { "simulator" }, "real_available": real_available, "device_state": device.state})
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ModeReq { real: bool }

fn set_mode(app: &App, body: &str) -> (u16, Value) {
    let req: ModeReq = match serde_json::from_str(body) {
        Ok(req) => req,
        Err(error) => return (400, json!({"error": error.to_string()})),
    };
    if req.real && app.driver == "sim" {
        return (400, json!({"error": "this installation has no real driver configured"}));
    }
    if req.real && !app.port_path.trim().is_empty() {
        let status = probe_device(app);
        app.state.lock().unwrap_or_else(|error| error.into_inner()).device = status.clone();
        if !status.laser_detected {
            return (503, json!({"error":"K6 laser is unavailable","device":status}));
        }
    }
    let mut state = app.state.lock().unwrap();
    if !state.workflow.idle() {
        return (409, json!({"error": "finish or skip the planned attempt before changing mode"}));
    }
    if let Err(error) = reset_device(app) { return (503, json!({"error":error})); }
    if mode_with_device(app, &state.device)["real"] != req.real {
        if let Some(review) = state.review.as_mut() { review.accepted.clear(); }
    }
    app.simulated.store(!req.real, Ordering::SeqCst);
    let result = mode_with_device(app, &state.device);
    log(app, json!({"event": "mode", "mode": result["mode"], "at": now()}));
    (200, result)
}

fn run_hat_audio_test(app: &Arc<App>) -> (u16, Value) {
    if !app.hat_audio_output {
        return (503, json!({"error":"HAT_AUDIO_OUTPUT is disabled"}));
    }
    if let Err(result) = hat_test_is_available(app) {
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
        let commands = [
            ["amixer", "-c", "wm8960soundcard", "sset", "Playback", "255,255"],
            ["amixer", "-c", "wm8960soundcard", "sset", "Speaker", "109,109"],
            ["amixer", "-c", "wm8960soundcard", "sset", "Speaker AC", "4"],
            ["amixer", "-c", "wm8960soundcard", "sset", "Speaker DC", "4"],
            ["amixer", "-c", "wm8960soundcard", "sset", "Left Output Mixer PCM", "on"],
            ["amixer", "-c", "wm8960soundcard", "sset", "Right Output Mixer PCM", "on"],
        ];
        let result = commands.into_iter().try_for_each(|command| {
            std::process::Command::new(command[0])
                .args(&command[1..])
                .output()
                .map_err(|error| format!("start {}: {error}", command[0]))
                .and_then(|output| {
                    output.status.success().then_some(()).ok_or_else(|| {
                        format!(
                            "{} failed: {}",
                            command.join(" "),
                            String::from_utf8_lossy(&output.stderr).trim()
                        )
                    })
                })
        }).and_then(|()| {
            std::process::Command::new("hat-audio-beep")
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
    (202, json!({"hat_audio_test":true,"message":"Watch the HAT and listen for the short tone"}))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct HatFeedbackReq {
    test: String,
    result: String,
    #[serde(default)]
    comment: String,
}

fn submit_hat_feedback(app: &Arc<App>, body: &str) -> (u16, Value) {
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

fn hat_feedback(app: &App, limit: usize) -> Vec<Value> {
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

fn hat_test_is_available(app: &Arc<App>) -> Result<(), (u16, Value)> {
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
    Ok(())
}

fn run_hat_display_test(app: &Arc<App>) -> (u16, Value) {
    if !app.hat_display_available.load(Ordering::SeqCst) {
        return (503, json!({"error":"HAT_DISPLAY is disabled"}));
    }
    if let Err(result) = hat_test_is_available(app) {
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

fn run_hat_led_test(app: &Arc<App>, body: &str) -> (u16, Value) {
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
        _ => return (400, json!({"error":"color must be red, green or blue"})),
    };
    if let Err(result) = hat_test_is_available(app) {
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

fn run_hat_microphone_test(app: &Arc<App>) -> (u16, Value) {
    if !app.hat_audio_input {
        return (503, json!({"error":"HAT_AUDIO_INPUT is disabled"}));
    }
    if let Err(result) = hat_test_is_available(app) {
        return result;
    }
    {
        let mut state = app.state.lock().unwrap_or_else(|error| error.into_inner());
        state.hat_microphone_test = true;
        state.hat_microphone_wav = None;
        state.hat_microphone_wav_at = None;
        state.hat_microphone_result = None;
    }
    app.hat_display_activity_ms.store(now_ms(), Ordering::SeqCst);
    let app = app.clone();
    std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(1500));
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
        let wav = std::fs::read(&capture_path);
        let _ = std::fs::remove_file(&capture_path);
        let mut state = app.state.lock().unwrap_or_else(|error| error.into_inner());
        state.hat_microphone_test = false;
        let captured_at = now();
        state.hat_microphone_result = Some(match &result {
            Ok(output) => parse_microphone_summary(&String::from_utf8_lossy(&output.stdout)),
            Err(error) => json!({"ok":false,"error":error}),
        });
        if let Ok(wav) = wav
            .map_err(|error| error.to_string())
            .and_then(|wav| hat_display::browser_wav(&wav))
        {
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
                    if ["channels","rate","bits","frames","bytes"].contains(&key) {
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
                            if let Ok(number) = value.parse::<u64>() { channel[key] = json!(number); }
                        }
                        "rms" => {
                            if let Ok(number) = value.parse::<f64>() { channel[key] = json!(number); }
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

fn hat_microphone_recording(app: &Arc<App>, req: Request) {
    let state = app.state.lock().unwrap_or_else(|error| error.into_inner());
    if state.hat_microphone_wav_at.is_some_and(|at| now().saturating_sub(at) >= 60) {
        drop(state);
        clear_hat_microphone_recording(app);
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

fn clear_hat_microphone_recording(app: &Arc<App>) -> (u16, Value) {
    let mut state = app.state.lock().unwrap_or_else(|error| error.into_inner());
    if state.hat_microphone_test {
        return (409, json!({"error":"wait for the microphone test to finish"}));
    }
    state.hat_microphone_wav = None;
    state.hat_microphone_wav_at = None;
    (200, json!({"cleared":true}))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PreviewReq {
    job: JobReq,
}

fn preview(app: &App, body: &str) -> (u16, Value) {
    let req: PreviewReq = match serde_json::from_str(body) {
        Ok(r) => r,
        Err(e) => return (400, json!({"error": e.to_string()})),
    };
    if let Err(error) = display_for(app, &req.job) { return (400, json!({"error":error})); }
    let placement = match job::placement(&req.job, &app.materials, &app.info) {
        Ok(placement) => placement,
        Err(error) => return (400, json!({"error": error})),
    };
    match job::stages(&req.job, &app.materials, &app.info) {
        Ok(stages) => match job_preview(app, &req.job, placement, stages.iter()) {
            Ok(value) => (200, value),
            Err(error) => (500, json!({"error":error})),
        },
        Err(e) => (400, json!({"error": e})),
    }
}

fn display_for(app: &App, job: &JobReq) -> Result<templates::Display, String> {
    match &job.template {
        None => Ok(templates::Display::default()),
        Some(id) => app.templates.iter().find(|template| &template.id == id).map(|template| template.display.clone()).ok_or_else(|| format!("unknown template '{id}'")),
    }
}

fn job_preview<'a>(app: &App, job: &JobReq, placement: compose::place::Placement, stages: impl IntoIterator<Item = &'a job::Stage>) -> Result<Value, String> {
    let stages = stages.into_iter().map(|stage| {
        let burns = stage.burns.iter().map(|burn| Ok(json!({
            "x_mm":r2(burn.x_mm), "y_mm":r2(burn.y_mm),
            "w_mm":r2(app.info.mm(burn.raster.width)), "h_mm":r2(app.info.mm(burn.raster.height)),
            "width_px":burn.raster.width, "height_px":burn.raster.height,
            "svg":raster_svg(&burn.raster), "png":raster_png(&burn.raster)?,
        }))).collect::<Result<Vec<Value>, String>>()?;
        Ok(json!({"name":stage.name,"side":stage.side,"goal":stage.goal,"values":stage.values,"burns":burns}))
    }).collect::<Result<Vec<Value>, String>>()?;
    Ok(json!({"display": display_for(app, job).unwrap_or_default(), "layout": {
            "reach_mm": [r2(app.info.reach_mm.0), r2(app.info.reach_mm.1)],
            "piece": rect_json(placement.piece),
            "etch": placement.etch_area().map(rect_json),
        }, "stages":stages}))
}

fn raster_png(raster: &laser::Raster) -> Result<String, String> {
    let stride = (raster.width as usize + 7) / 8;
    let mut pixels = vec![255u8; stride * raster.height as usize];
    for row in 0..raster.height {
        for column in 0..raster.width {
            if raster.get(column, row) { pixels[row as usize * stride + column as usize / 8] &= !(1 << (7 - column % 8)); }
        }
    }
    let mut bytes = Vec::new();
    {
        let mut encoder = png::Encoder::new(&mut bytes, raster.width, raster.height);
        encoder.set_color(png::ColorType::Grayscale);
        encoder.set_depth(png::BitDepth::One);
        let mut writer = encoder.write_header().map_err(|error| error.to_string())?;
        writer.write_image_data(&pixels).map_err(|error| error.to_string())?;
    }
    Ok(format!("data:image/png;base64,{}", base64::engine::general_purpose::STANDARD.encode(bytes)))
}

fn submit_review(app: &App, body: &str) -> (u16, Value) {
    let request: PreviewReq = match serde_json::from_str(body) {
        Ok(request) => request,
        Err(_) => return (400, json!({"error":"expected a job object"})),
    };
    let template = match selected_template(app, &request.job) { Ok(template) => template, Err(error) => return (400, json!({"error":error})) };
    let job = match template.values(&request.job).and_then(|values| template.compose(&request.job, &values)) {
        Ok(job) => job,
        Err(error) => return (400, json!({"error":error})),
    };
    store_review(app, job, None)
}

fn selected_template<'a>(app: &'a App, job: &JobReq) -> Result<&'a templates::Template, String> {
    app.templates.iter().find(|template| Some(&template.id) == job.template.as_ref()).ok_or_else(|| "select a declared use-case template first".into())
}

fn store_review(app: &App, job: JobReq, expected_review: Option<Option<String>>) -> (u16, Value) {
    let generation_started = Instant::now();
    let result = job::stages(&job, &app.materials, &app.info);
    let raster_generation_ms = generation_started.elapsed().as_millis() as u64;
    let stages = match result {
        Ok(stages) => stages.into_iter().map(Arc::new).collect(),
        Err(error) => return (400, json!({"error":error})),
    };
    let id = format!("review-{}", SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_nanos());
    let review = Review {id, job, stages, accepted:vec![], raster_generation_ms};
    let value = match review_json(app, &review) {
        Ok(value) => value,
        Err(error) => return (500, json!({"error":error})),
    };
    let mut state = app.state.lock().unwrap();
    if !state.workflow.idle() { return (409, json!({"error":"finish the active attempt before replacing the review"})); }
    if expected_review.as_ref().map(|expected| state.review.as_ref().map(|review| &review.id) != expected.as_ref()).unwrap_or(false) { return (409, json!({"error":"review changed; reload before editing"})); }
    state.review = Some(review);
    (200, value)
}

fn review_json(app: &App, review: &Review) -> Result<Value, String> {
    let placement = job::placement(&review.job, &app.materials, &app.info)?;
    let preview_started = Instant::now();
    let mut value = job_preview(app, &review.job, placement, review.stages.iter().map(Arc::as_ref))?;
    let preview_encoding_ms = preview_started.elapsed().as_millis() as u64;
    value["timing"] = json!({"raster_generation_ms":review.raster_generation_ms,"preview_encoding_ms":preview_encoding_ms});
    value["review_id"] = json!(review.id);
    value["accepted_stages"] = json!(review.accepted);
    let template = selected_template(app, &review.job)?;
    value["fields"] = template.project(&template.values(&review.job)?);
    value["template"] = json!(template);
    let mut job = json!(review.job);
    for item in job["items"].as_array_mut().unwrap() { item.as_object_mut().unwrap().remove("content"); }
    value["job"] = job;
    Ok(value)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct FormReq {
    template: String,
    review_id: Option<String>,
    fields: std::collections::BTreeMap<String, Value>,
    piece: String,
    backing: Option<String>,
    placement: job::Where,
    guide: bool,
}

fn edit_form(app: &App, body: &str) -> (u16, Value) {
    let request: FormReq = match serde_json::from_str(body) { Ok(request) => request, Err(_) => return (400, json!({"error":"invalid template form"})) };
    let Some(template) = app.templates.iter().find(|template| template.id == request.template) else { return (400, json!({"error":"unknown template"})); };
    let previous = app.state.lock().unwrap().review.clone();
    let (mut base, mut values) = match (&request.review_id, previous) {
        (Some(id), Some(review)) if &review.id == id && review.job.template.as_ref() == Some(&request.template) => {
            let values = match template.values(&review.job) { Ok(values) => values, Err(error) => return (400, json!({"error":error})) };
            (review.job, values)
        }
        (None, None) => (JobReq {template:Some(request.template.clone()),piece:request.piece.clone(),backing:request.backing.clone(),placement:request.placement,guide:request.guide,items:vec![],values:laser::Values::new()}, template.defaults()),
        _ => return (409, json!({"error":"review changed; reload it or explicitly discard before selecting another type"})),
    };
    if let Err(error) = template.edit(&mut values, &request.fields) { return (403, json!({"error":error})); }
    base.piece = request.piece; base.backing = request.backing; base.placement = request.placement; base.guide = request.guide;
    match template.compose(&base, &values) {
        Ok(job) => store_review(app, job, Some(request.review_id)),
        Err(error) => (400, json!({"error":error})),
    }
}

fn discard_review(app: &App) -> (u16, Value) {
    let mut state = app.state.lock().unwrap();
    if !state.workflow.idle() { return (409, json!({"error":"finish the active attempt first"})); }
    state.review = None;
    (200, json!({"discarded":true}))
}

fn current_review(app: &App) -> (u16, Value) {
    let review = app.state.lock().unwrap().review.clone();
    match &review {
        None => (404, json!({"error":"no submitted review"})),
        Some(review) => match review_json(app, review) {
            Ok(value) => (200, value),
            Err(error) => (500, json!({"error":error})),
        },
    }
}

fn active_preview(app: &App) -> (u16, Value) {
    let (attempt, work) = {
        let state = app.state.lock().unwrap();
        (state.workflow.attempt().map(|attempt| attempt.record.clone()), state.workflow.attempt().map(|attempt| attempt.work.clone()))
    };
    let (Some(attempt), Some(Work::Job(job, stage, _))) = (attempt, work) else {
        return (404, json!({"error":"no card attempt to preview"}));
    };
    match job::placement(&job, &app.materials, &app.info) {
        Ok(placement) => {
            let mut preview = match job_preview(app, &job, placement, std::iter::once(stage.as_ref())) {
                Ok(preview) => preview,
                Err(error) => return (500, json!({"error":error})),
            };
            preview["attempt_id"] = json!(attempt.id);
            (200, preview)
        }
        Err(error) => (400, json!({"error":error})),
    }
}

fn rect_json(rect: laser::Rect) -> Value {
    json!({"x": r2(rect.x), "y": r2(rect.y), "w": r2(rect.w), "h": r2(rect.h)})
}

pub(crate) fn raster_svg(raster: &laser::Raster) -> String {
    let mut path = String::new();
    for row in 0..raster.height {
        let mut column = 0;
        while column < raster.width {
            if !raster.get(column, row) { column += 1; continue; }
            let start = column;
            while column < raster.width && raster.get(column, row) { column += 1; }
            let length = column - start;
            let _ = write!(path, "M{start} {row}h{length}v1h-{length}z");
        }
    }
    format!("<svg xmlns=\"http://www.w3.org/2000/svg\" viewBox=\"0 0 {} {}\"><rect width=\"100%\" height=\"100%\" fill=\"white\"/><path d=\"{path}\" fill=\"black\"/></svg>", raster.width, raster.height)
}

fn test_preview(app: &App, body: &str) -> (u16, Value) {
    let req: PlanReq = match serde_json::from_str(body) {
        Ok(req) => req,
        Err(error) => return (400, json!({"error": error.to_string()})),
    };
    let Some(step) = req.step else { return (400, json!({"error": "step required"})); };
    let Some(test) = app.test_catalog.iter().find(|test| test.step == step) else {
        return (400, json!({"error": "test is not in the startup catalog"}));
    };
    let result = prepare_test(app, test, req.params, req.material.as_deref()).and_then(|(params, goal)| {
        let raster = ladder::preview_raster(step, &params, &app.info)?;
        let svg = raster.as_ref().map(|raster| raster_svg(raster));
        let note = match step {
            Step::Frame => "Schematic of the laser-off BOUNDS frame; not a live projection or burn result.",
            Step::Registration => "Composite of both reviewed passes; pass B includes the long leading line.",
            Step::VerticalComparison => "Exact composite of the three separately homed A/B/C jobs. D is an independent follow-up test; inspect only after the supervised run stops.",
            Step::PowerSweep => "Exact composite pixels of the frame and nine separate line jobs; per-job powers and bed placement are in the goal. The frame's top edge replaces the first full-power line. Power 0 is not confirmed laser-off; every mark may be active.",
            Step::AudioPowerSweepLow => "Projection of one 20 mm box and nine fixed-power lines. Every mark is at the minimum nonzero power; nominal no-mark is not guaranteed.",
            Step::AudioPowerSweepFull => "Projection of one 20 mm box and nine fixed-power lines. Every mark is at full power; marking is expected.",
            _ => "Pattern preview only; it is not a burn result.",
        };
        Ok(json!({"goal": goal, "svg": svg, "mode": mode(app), "note": note}))
    });
    match result { Ok(value) => (200, value), Err(error) => (400, json!({"error": error})) }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PlanReq {
    step: Option<Step>,
    #[serde(default)]
    params: Params,
    /// Material id for a ladder step. Its settings, under any explicit values.
    material: Option<String>,
    review_id: Option<String>,
    #[serde(default)]
    placement_confirmed: bool,
    #[serde(default)]
    stage: usize,
}

/// Fix the goal before anything runs.
fn plan(app: &App, body: &str) -> (u16, Value) {
    let mut req: PlanReq = match serde_json::from_str(body) {
        Ok(r) => r,
        Err(e) => return (400, json!({"error": e.to_string()})),
    };
    if let Some(id) = req.review_id.take() {
        if req.step.is_some() { return (400, json!({"error":"review_id cannot be combined with step"})); }
        let mut state = app.state.lock().unwrap();
        if !state.workflow.idle() { return (409, json!({"error":"finish the active attempt first"})); }
        let Some(review) = state.review.as_ref().filter(|review| review.id == id) else {
            return (409, json!({"error":"review is missing or stale; preview again"}));
        };
        let Some(stage) = review.stages.get(req.stage).cloned() else { return (400, json!({"error":"invalid review stage"})); };
        if (0..req.stage).any(|index| !review.accepted.contains(&index)) { return (409, json!({"error":"accept previous stage observations before continuing"})); }
        if stage.side == Some(job::Side::Back) && !req.placement_confirmed { return (409, json!({"error":"confirm the card is flipped and the back is placed correctly"})); }
        let prepared = match job::prepare(&stage, &app.info) { Ok(prepared) => Arc::new(prepared), Err(error) => return (400, json!({"error":error})) };
        let work = Work::Job(review.job.clone(), stage.clone(), prepared);
        let record = AttemptRecord { id:format!("{}-{}",SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_nanos(),stage.name), goal:stage.goal.clone(), machine:app.info.model.into(), mode:mode_with_device(app, &state.device)["mode"].as_str().unwrap().into(), planned:now(), target:Target::Card { review_id:id, stage:req.stage, stage_name:stage.name.clone(), template:review.job.template.clone() } };
        let planned = Attempt { record, work };
        let attempt = planned.view();
        state.review.as_mut().unwrap().accepted.retain(|index| *index < req.stage);
        if let Err(error) = state.workflow.plan(planned) { return (409, json!({"error":error})); }
        return (200, attempt);
    }
    let Some(step) = req.step else { return (400, json!({"error":"step required"})); };
    let Some(definition) = app.test_catalog.iter().find(|definition| definition.step == step) else {
        return (400, json!({"error":"test is not in the startup catalog"}));
    };
    if definition.requires_analyzer && !audio::analyzer_is_available(app) {
        return (503, json!({"error":"audio analyzer is unavailable"}));
    }
    let (params, goal) = match prepare_test(app, definition, req.params, req.material.as_deref()) {
        Ok(prepared) => prepared,
        Err(e) => return (400, json!({"error": e})),
    };
    let prepared = match step.prepare(&params, &app.info) { Ok(prepared) => Arc::new(prepared), Err(error) => return (400, json!({"error":error})) };
    let work = Work::Step(step, params, prepared);
    let mut s = app.state.lock().unwrap();
    if definition.requires_real && app.simulated.load(Ordering::SeqCst) { return (409, json!({"error":"this test requires Real mode"})); }
    let record = AttemptRecord { id:format!("{}-{}", SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_nanos(), serde_json::to_value(step).unwrap().as_str().unwrap()), goal, machine:app.info.model.into(), mode:mode_with_device(app, &s.device)["mode"].as_str().unwrap().into(), planned:now(), target:Target::Test { step, material:req.material } };
    let planned = Attempt { record, work };
    let attempt = planned.view();
    if let Err(error) = s.workflow.plan(planned) { return (409, json!({"error":error})); }
    (200, attempt)
}

const DEFAULT_SYNC_CUE_POST_LEAD_MS: u16 = 700;
const SYNC_CUE_DURATION_MS: u16 = 2000;

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct RunReq {
    attempt_id: Option<String>,
    #[serde(default)]
    sync_marker: bool,
    recording_id: Option<String>,
    cue_duration_ms: Option<u16>,
    post_cue_lead_ms: Option<u16>,
    #[serde(default)]
    raster_trace: bool,
}

fn run(app: &Arc<App>, body: &str) -> (u16, Value) {
    let req: RunReq = if body.trim().is_empty() {
        RunReq::default()
    } else {
        match serde_json::from_str(body) {
            Ok(req) => req,
            Err(error) => return (400, json!({"error": error.to_string()})),
        }
    };
    if req.raster_trace && !app.debug { return (400, json!({"error":"raster trace requires DEBUG=true"})); }
    let post_cue_lead_ms = req.post_cue_lead_ms.unwrap_or(DEFAULT_SYNC_CUE_POST_LEAD_MS);
    if req.sync_marker {
        let Some(recording_id) = req.recording_id.as_deref() else { return (400, json!({"error":"recording_id is required when sync_marker is true"})); };
        if recording_id.len() != 6 || !recording_id.bytes().all(|byte| byte.is_ascii_digit()) {
            return (400, json!({"error":"recording_id must be six decimal digits"}));
        }
        if req.cue_duration_ms != Some(SYNC_CUE_DURATION_MS) || post_cue_lead_ms > 2000 {
            return (400, json!({"error":"sync cue duration must be 2000 ms and post-cue lead must be 0..=2000 ms"}));
        }
    }
    let (attempt, trace_state) = {
        let mut s = app.state.lock().unwrap();
        let Some(planned) = s.workflow.attempt() else {
            return (409, json!({"error": "plan first"}));
        };
        let a = &planned.record;
        if a.mode == "real"
            && !app.port_path.trim().is_empty()
            && !s.device.laser_detected
        {
            return (503, json!({"error":"K6 laser is unavailable","device":s.device.clone()}));
        }
        if req.attempt_id.as_deref().is_some_and(|attempt_id| attempt_id != a.id) {
            return (409, json!({"error":"attempt_id does not match the planned attempt"}));
        }
        let requires_sync_marker = a.step().and_then(|step| app.test_catalog.iter().find(|definition| definition.step == step)).map(|definition| definition.requires_sync_marker).unwrap_or(false);
        if requires_sync_marker && !req.sync_marker {
            return (409, json!({"error":"audio-recorded power sweep requires its recording-ID sync marker"}));
        }
        if req.sync_marker {
            let expected = attempt_recording_id(&a.id);
            if expected.as_deref() != req.recording_id.as_deref() {
                return (409, json!({"error":"recording_id does not match the planned attempt"}));
            }
        }
        let trace_state = if app.debug && a.mode == "real" {
            match create_trace_file(app, &a.id) {
                Ok(state) => Some(state),
                Err(error) => return (507, json!({"error":format!("could not reserve trace file: {error}")})),
            }
        } else { None };
        let started = match s.workflow.start(req.attempt_id.as_deref()) { Ok(attempt) => attempt, Err(error) => return (409, json!({"error":error})) };
        s.progress = None;
        s.band_timings.clear();
        s.receive_trace = None;
        app.cancel_requested.store(false, Ordering::SeqCst);
        (started, trace_state)
    };
    let attempt_id = attempt.record.id.clone();
    if req.sync_marker {
        let cue_duration_ms = req.cue_duration_ms.unwrap_or(SYNC_CUE_DURATION_MS);
        let recording_id = req.recording_id.clone().unwrap_or_default();
        log(app, json!({"event":"sync_marker","attempt_id":attempt_id,"recording_id":recording_id,"encoding":"three-tone preamble + six DTMF digits (last six attempt-id digits)","cue":"preamble_dtmf6","cue_duration_ms":cue_duration_ms,"post_cue_lead_ms":post_cue_lead_ms,"cue_to_request_ms":cue_duration_ms + post_cue_lead_ms,"at_ms":now_ms()}));
    }
    if app.executor.try_send(DeviceCommand::Run(attempt, trace_state, req.raster_trace)).is_err() {
        let outcome = Outcome { ok:false, saw:"device executor is unavailable".into(), started:now(), ended:now(), elapsed_ms:0, band_timings:vec![], receive_trace:None };
        let _ = app.state.lock().unwrap().workflow.finish(&attempt_id, outcome);
        return (503, json!({"error":"device executor is unavailable"}));
    }
    (202, json!({"running": true, "attempt_id":attempt_id, "sync_marker":req.sync_marker, "recording_id":req.recording_id}))
}

pub(crate) fn attempt_recording_id(attempt_id: &str) -> Option<String> {
    let prefix = attempt_id.split('-').next()?;
    if prefix.len() < 6 || !prefix.bytes().all(|byte| byte.is_ascii_digit()) { return None; }
    Some(prefix[prefix.len() - 6..].to_owned())
}

pub(crate) fn now_ms() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_millis() as u64
}

fn reset_device(app: &App) -> Result<(), &'static str> {
    let (done, completed) = sync_channel(0);
    app.executor.try_send(DeviceCommand::Reset(done)).map_err(|_| "device executor is unavailable")?;
    completed.recv().map_err(|_| "device executor stopped before resetting")
}

fn execute(app: &App, work: &Work, slot: &mut Option<Box<dyn Machine>>, trace_file: Option<Arc<Mutex<TraceFileState>>>, trace_raster: bool) -> Result<String, String> {
    if app.cancel_requested.load(Ordering::SeqCst) { return Err("execution cancelled before device access".into()); }
    let talk = work.step() == Some(Step::Talk);
    let trace_enabled = app.debug && trace_file.is_some();
    let trace_sink: Option<TraceSink> = trace_file.map(|writer| {
        let sink: TraceSink = Arc::new(move |event| write_trace_event(&writer, event));
        sink
    });
    let mut traced_while_opening = false;
    if talk || slot.is_none() {
        *slot = None;
        // The stop handle shares the port's exclusive lock: drop it too, or the reopen fails.
        *app.stopper.lock().unwrap() = None;
        let mut m = open(app).map_err(|e| e.to_string())?;
        *app.stopper.lock().unwrap() = m.stopper().ok();
        if trace_enabled {
            m.set_receive_trace(true);
            m.set_receive_trace_sink(trace_sink.clone(), trace_raster);
            traced_while_opening = true;
        }
        if app.cancel_requested.load(Ordering::SeqCst) { return Err("execution cancelled before connection".into()); }
        if !talk {
            m.connect().map_err(|e| e.to_string())?;
        }
        *slot = Some(m);
    }
    let m = slot.as_mut().unwrap();
    if app.cancel_requested.load(Ordering::SeqCst) { return Err("execution cancelled before stage".into()); }
    let mut progress = |progress: Progress| {
        let mut state = app.state.lock().unwrap();
        state.progress = Some(progress);
        if matches!(progress.phase, ProgressPhase::ReportedComplete | ProgressPhase::AssumedComplete) { state.band_timings.push(progress); }
    };
    if trace_enabled && !traced_while_opening {
        m.set_receive_trace(true);
        m.set_receive_trace_sink(trace_sink, trace_raster);
    }
    let r = work.prepared().run(m.as_mut(), &mut progress, &|| app.cancel_requested.load(Ordering::SeqCst));
    if trace_enabled {
        let trace = m.take_receive_trace();
        m.set_receive_trace_sink(None, false);
        let mut state = app.state.lock().unwrap();
        state.receive_trace = Some(json!({"bytes_captured":trace.bytes_captured,"duration_ms":trace.duration_ms,"started_at_unix_ms":trace.started_at_unix_ms}));
    }
    if r.is_err() {
        // Reopen next time; the link state is unknown after an error.
        *slot = None;
    }
    r
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct VerdictReq {
    id: Option<String>,
    status: VerdictStatus,
    #[serde(default)]
    comment: String,
}

fn verdict(app: &App, body: &str) -> (u16, Value) {
    let req: VerdictReq = match serde_json::from_str(body) {
        Ok(r) => r,
        Err(e) => return (400, json!({"error": e.to_string()})),
    };
    let status = req.status;
    if status != VerdictStatus::Ok && req.comment.trim().is_empty() {
        return (400, json!({"error": "deviation and skipped need a comment"}));
    }
    let mut s = app.state.lock().unwrap();
    if let Some(id) = &req.id {
        if s.workflow.attempt().map(|attempt| &attempt.record.id) != Some(id) {
            let entries = read_log(app);
            if entries.iter().any(|entry| entry["event"] == "verdict" && entry["id"] == id.as_str()) {
                return (409, json!({"error": "this attempt already has a verdict"}));
            }
            let Some(ran) = entries.iter().find(|entry| entry["event"] == "ran" && entry["attempt"]["id"] == id.as_str()) else {
                return (404, json!({"error": "no completed attempt with this id"}));
            };
            if status == VerdictStatus::Skipped {
                return (409, json!({"error": "the test ran; record OK or Deviation, not Skipped"}));
            }
            let entry = json!({"event": "verdict", "id": id, "material": ran["attempt"]["material"], "goal": ran["attempt"]["goal"], "status": status, "comment": req.comment, "at": now()});
            log(app, entry.clone());
            return (200, entry);
        }
    }
    let (attempt, accepted) = match s.workflow.judge(status, &req.comment) { Ok(result) => result, Err(error) => return (409, json!({"error":error})) };
    let a = attempt.record;
    if accepted {
        if let Target::Card { review_id, stage, .. } = &a.target {
            if let Some(review) = s.review.as_mut().filter(|review| review.id == *review_id) { review.accepted.push(*stage); }
        }
    }
    let entry = json!({"event": "verdict", "id": a.id, "material": a.material(), "goal": a.goal, "status": status, "comment": req.comment, "at": now()});
    s.progress = None;
    drop(s);
    log(app, entry.clone());
    (200, entry)
}

#[cfg(test)]
mod hat_display_state_tests {
    use super::{hat_backlight_enabled, hat_state, parse_microphone_summary, HatMode, HatState};

    #[test]
    fn running_always_selects_the_warning_scene() {
        assert_eq!(
            hat_state("running", true, false, false, false, false, Some(42), None),
            HatState::Operating {
                mode: HatMode::Real,
                percent: Some(42),
            }
        );
    }

    #[test]
    fn mode_review_pending_and_verdict_select_the_expected_screens() {
        assert_eq!(
            hat_state("idle", false, false, false, false, false, None, None),
            HatState::Ready { mode: HatMode::Simulator }
        );
        assert_eq!(
            hat_state("idle", true, true, false, false, false, None, None),
            HatState::ReviewLoaded { mode: HatMode::Real }
        );
        assert_eq!(
            hat_state("planned", false, true, false, false, false, None, None),
            HatState::BurnPending { mode: HatMode::Simulator }
        );
        assert_eq!(
            hat_state("awaiting_verdict", true, true, false, false, false, None, Some(true)),
            HatState::ReviewLoaded { mode: HatMode::Real }
        );
        assert_eq!(
            hat_state("awaiting_verdict", true, true, false, false, false, None, Some(false)),
            HatState::Stopped { mode: HatMode::Real }
        );
        assert_eq!(
            hat_state("idle", true, true, true, false, false, None, None),
            HatState::AudioTest { mode: HatMode::Real }
        );
        assert_eq!(
            hat_state("idle", true, false, false, true, false, None, None),
            HatState::MicrophoneTest { mode: HatMode::Real }
        );
        assert_eq!(
            hat_state("idle", true, false, false, false, true, None, None),
            HatState::DisplayTest { mode: HatMode::Real }
        );
    }

    #[test]
    fn inactivity_turns_off_idle_display_but_not_an_operating_warning() {
        let ready = HatState::Ready { mode: HatMode::Simulator };
        assert!(hat_backlight_enabled(ready, 299, 300));
        assert!(!hat_backlight_enabled(ready, 300, 300));
        assert!(hat_backlight_enabled(
            HatState::Operating {
                mode: HatMode::Real,
                percent: None,
            },
            86_400,
            300,
        ));
    }

    #[test]
    fn microphone_summary_preserves_both_channels() {
        let summary = parse_microphone_summary(
            "capture: device=hw:CARD=wm8960soundcard,DEV=0 channels=2 rate=16000 bits=32 frames=8 bytes=64\n\
             channel=0 peak=15 rms=4.5 nonzero=8/8\n\
             channel=1 peak=19 rms=5.5 nonzero=7/8",
        );
        assert_eq!(summary["channels"], 2);
        assert_eq!(summary["channels_summary"][0]["channel"], 0);
        assert_eq!(summary["channels_summary"][0]["nonzero"], 8);
        assert_eq!(summary["channels_summary"][1]["peak"], 19);
        assert_eq!(summary["channels_summary"][1]["nonzero"], 7);
    }
}

/// Works mid-burn: uses the stop handle, not the machine lock.
fn stop(app: &App) -> (u16, Value) {
    let state = app.state.lock().unwrap();
    app.cancel_requested.store(true, Ordering::SeqCst);
    let sent = match app.stopper.lock().unwrap().as_mut() {
        Some(s) => s.stop().is_ok(),
        None => false,
    };
    let cancel_requested = state.workflow.running();
    drop(state);
    log(app, json!({"event": "stop", "sent": sent, "cancel_requested": cancel_requested, "at": now()}));
    (200, json!({"sent": sent, "cancel_requested": cancel_requested}))
}

use serde::{Deserialize, Serialize};
use std::fs::{self, File};
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, RwLock};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tiny_http::{Header, Method, Response, Server};

const I2C_RDWR: libc::c_ulong = 0x0707;
const CW2015_ADDRESS: u16 = 0x62;
const MAX17040_ADDRESS: u16 = 0x36;

// Linux GPIO chardev v1 ioctls (identical ABI on 32-bit ARMv6 and 64-bit ARM64)
const GPIOHANDLE_REQUEST_INPUT: u32 = 0x01;
const GPIO_GET_LINEHANDLE_IOCTL: libc::Ioctl =
    iorw::<GpioHandleRequest>(0xB4, 0x03);
const GPIOHANDLE_GET_LINE_VALUES_IOCTL: libc::Ioctl =
    iorw::<GpioHandleData>(0xB4, 0x08);

const fn iorw<T>(ty: u8, nr: u8) -> libc::Ioctl {
    (((3u32) << 30) | ((std::mem::size_of::<T>() as u32) << 16) | ((ty as u32) << 8) | (nr as u32))
        as libc::Ioctl
}

#[repr(C)]
struct GpioHandleRequest {
    lineoffsets: [u32; 64],
    flags: u32,
    default_values: [u8; 64],
    consumer_label: [u8; 32],
    lines: u32,
    fd: i32,
}

#[repr(C)]
struct GpioHandleData {
    values: [u8; 64],
}

#[derive(Clone, Deserialize)]
struct Config {
    #[serde(default = "default_profile")]
    profile: String,
    server: ServerConfig,
    i2c: I2cConfig,
    external_power: ExternalPowerConfig,
    shutdown: ShutdownConfig,
    #[serde(default)]
    mqtt: MqttConfig,
}

type Measurement = (&'static str, String, f32, Option<f32>);

fn read_ina219(file: &File) -> Result<Measurement, String> {
    const ADDRESS: u16 = 0x40;
    let bus_voltage = read_word(file, ADDRESS, 0x02).map_err(|error| error.to_string())?;
    let volts = f32::from(bus_voltage >> 3) * 0.004;
    if !(0.0..=36.0).contains(&volts) {
        return Err(format!("implausible INA219 bus voltage {volts:.3} V"));
    }
    Ok(("INA219", "0x40".into(), volts, None))
}

#[derive(Clone, Deserialize)]
struct ServerConfig {
    bind: String,
    #[serde(default = "default_poll_secs")]
    poll_secs: u64,
}

#[derive(Clone, Deserialize)]
struct I2cConfig {
    #[serde(default = "default_i2c_device")]
    device: PathBuf,
    #[serde(default = "default_detectors")]
    detectors: Vec<String>,
}

#[derive(Clone, Deserialize)]
struct ExternalPowerConfig {
    #[serde(default = "default_unconfigured_pin")]
    pin: i32,
    #[serde(default = "default_true")]
    active_high: bool,
    #[serde(default)]
    chip: String,
}

#[derive(Clone, Deserialize)]
struct ShutdownConfig {
    #[serde(default)]
    enabled: bool,
    #[serde(default)]
    operator_enabled: bool,
    #[serde(default)]
    operator_token_file: String,
    #[serde(default)]
    dry_run: bool,
    #[serde(default)]
    command: String,
    #[serde(default = "default_grace_secs")]
    grace_secs: u64,
    #[serde(default = "default_low_battery")]
    low_battery_percent: f32,
    #[serde(default = "default_warning")]
    warning_percent: f32,
    #[serde(default = "default_application_quiesce")]
    application_quiesce_percent: f32,
}

#[derive(Clone, Deserialize)]
struct MqttConfig {
    #[serde(default)]
    enabled: bool,
    #[serde(default)]
    broker_url: String,
    #[serde(default = "default_mqtt_topic")]
    topic_prefix: String,
}

impl Default for MqttConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            broker_url: String::new(),
            topic_prefix: default_mqtt_topic(),
        }
    }
}

fn default_poll_secs() -> u64 { 10 }
fn default_profile() -> String { "generic".into() }
fn default_i2c_device() -> PathBuf { PathBuf::from("/dev/i2c-1") }
fn default_detectors() -> Vec<String> { vec!["cw2015".into(), "max17040".into(), "ina219".into()] }
fn default_unconfigured_pin() -> i32 { -1 }
fn default_true() -> bool { true }
fn default_grace_secs() -> u64 { 600 }
fn default_low_battery() -> f32 { 25.0 }
fn default_warning() -> f32 { 60.0 }
fn default_application_quiesce() -> f32 { 50.0 }
fn default_mqtt_topic() -> String { "enterprise/spare".into() }

#[repr(C)]
#[derive(Clone, Copy)]
struct I2cMessage {
    addr: u16,
    flags: u16,
    len: u16,
    buf: *mut u8,
}

#[repr(C)]
struct I2cRdwrIoctlData {
    msgs: *mut I2cMessage,
    nmsgs: u32,
}

#[derive(Clone, Debug, Serialize)]
struct DetectorResult {
    detector: &'static str,
    address: String,
    available: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
}

#[derive(Clone, Debug, Serialize)]
struct PowerStatus {
    available: bool,
    gauge: Option<&'static str>,
    gauge_address: Option<String>,
    battery_percent: Option<f32>,
    battery_voltage_v: Option<f32>,
    external_power: Option<bool>,
    updated_at_unix: u64,
    note: String,
    detectors: Vec<DetectorResult>,
    shutdown_policy: ShutdownPolicy,
}

#[derive(Clone, Debug, Serialize)]
struct ShutdownPolicy {
    enabled: bool,
    operator_enabled: bool,
    dry_run: bool,
    supported_by_this_build: bool,
    configured_command_present: bool,
    grace_secs: u64,
    low_battery_percent: f32,
    warning_percent: f32,
    application_quiesce_percent: f32,
}

fn read_word(file: &File, address: u16, register: u8) -> io::Result<u16> {
    let mut output = [register];
    let mut value = [0_u8; 2];
    let mut messages = [
        I2cMessage { addr: address, flags: 0, len: 1, buf: output.as_mut_ptr() },
        I2cMessage { addr: address, flags: 1, len: 2, buf: value.as_mut_ptr() },
    ];
    let request = I2cRdwrIoctlData { msgs: messages.as_mut_ptr(), nmsgs: 2 };
    let result = unsafe { libc::ioctl(file.as_raw_fd(), I2C_RDWR as libc::Ioctl, &request) };
    if result < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok((u16::from(value[0]) << 8) | u16::from(value[1]))
}

/// Read external-power GPIO line via Linux gpiochip chardev ioctl.
/// Tries configured chip or falls back to `/dev/gpiochip4` (Pi 5 RP1) then `/dev/gpiochip0` (Pi Zero/3/4).
fn read_external_power(cfg: &ExternalPowerConfig) -> (Option<bool>, String) {
    if cfg.pin < 0 {
        return (None, "external-power pin is not configured".to_string());
    }
    let candidates: Vec<PathBuf> = if !cfg.chip.trim().is_empty() {
        vec![PathBuf::from(cfg.chip.trim())]
    } else {
        vec![PathBuf::from("/dev/gpiochip4"), PathBuf::from("/dev/gpiochip0")]
    };

    let mut last_err = String::new();
    for chip_path in &candidates {
        match read_gpio_line(chip_path, cfg.pin as u32) {
            Ok(raw_high) => {
                let present = if cfg.active_high { raw_high } else { !raw_high };
                return (
                    Some(present),
                    format!(
                        "external-power pin {} on {} reads {}",
                        cfg.pin,
                        chip_path.display(),
                        if present { "present" } else { "lost" }
                    ),
                );
            }
            Err(err) => last_err = format!("{}: {err}", chip_path.display()),
        }
    }
    (
        None,
        format!("external-power pin {} unreadable ({last_err})", cfg.pin),
    )
}

fn read_gpio_line(chip_path: &Path, line: u32) -> io::Result<bool> {
    let chip = File::open(chip_path)?;
    let mut req: GpioHandleRequest = unsafe { std::mem::zeroed() };
    req.lineoffsets[0] = line;
    req.flags = GPIOHANDLE_REQUEST_INPUT;
    let label = b"spare-pld";
    req.consumer_label[..label.len()].copy_from_slice(label);
    req.lines = 1;

    let rc = unsafe { libc::ioctl(chip.as_raw_fd(), GPIO_GET_LINEHANDLE_IOCTL, &mut req) };
    if rc < 0 {
        return Err(io::Error::last_os_error());
    }
    let handle_fd = unsafe { OwnedFd::from_raw_fd(req.fd) };
    let mut data: GpioHandleData = unsafe { std::mem::zeroed() };
    let rc2 = unsafe { libc::ioctl(handle_fd.as_raw_fd(), GPIOHANDLE_GET_LINE_VALUES_IOCTL, &mut data) };
    if rc2 < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(data.values[0] != 0)
}

fn build_shutdown_policy(config: &Config) -> ShutdownPolicy {
    ShutdownPolicy {
        enabled: config.shutdown.enabled,
        operator_enabled: config.shutdown.operator_enabled,
        dry_run: config.shutdown.dry_run,
        supported_by_this_build: config.shutdown.enabled || config.shutdown.operator_enabled,
        configured_command_present: !config.shutdown.command.trim().is_empty(),
        grace_secs: config.shutdown.grace_secs,
        low_battery_percent: config.shutdown.low_battery_percent,
        warning_percent: config.shutdown.warning_percent,
        application_quiesce_percent: config.shutdown.application_quiesce_percent,
    }
}

fn probe(config: &Config) -> PowerStatus {
    let mut detectors = Vec::new();
    let shutdown_policy = build_shutdown_policy(config);
    let (external_power, ext_note) = read_external_power(&config.external_power);

    let file = match File::options().read(true).write(true).open(&config.i2c.device) {
        Ok(file) => file,
        Err(error) => {
            for detector in &config.i2c.detectors {
                detectors.push(DetectorResult {
                    detector: detector_name(detector),
                    address: detector_address(detector),
                    available: false,
                    error: Some(error.to_string()),
                });
            }
            return unavailable(
                config,
                shutdown_policy,
                detectors,
                external_power,
                format!("cannot open {}: {error}; {ext_note}", config.i2c.device.display()),
            );
        }
    };

    let mut selected = None;
    for detector in &config.i2c.detectors {
        let candidate = match detector.as_str() {
            "cw2015" => read_cw2015(&file),
            "max17040" | "x1202" => read_max17040(&file),
            "ina219" => read_ina219(&file),
            unknown => Err(format!("unknown detector '{unknown}' in configuration")),
        };
        match candidate {
            Ok(measurement) => {
                detectors.push(DetectorResult {
                    detector: detector_name(detector),
                    address: detector_address(detector),
                    available: true,
                    error: None,
                });
                selected.get_or_insert(measurement);
            }
            Err(error) => detectors.push(DetectorResult {
                detector: detector_name(detector),
                address: detector_address(detector),
                available: false,
                error: Some(error),
            }),
        }
    }

    match selected {
        Some((gauge, address, voltage, percent)) => PowerStatus {
            available: true,
            gauge: Some(gauge),
            gauge_address: Some(address),
            battery_percent: percent,
            battery_voltage_v: Some(voltage),
            external_power,
            updated_at_unix: unix_now(),
            note: format!("{gauge} present; {ext_note}"),
            detectors,
            shutdown_policy,
        },
        None => unavailable(
            config,
            shutdown_policy,
            detectors,
            external_power,
            format!("No configured fuel-gauge detector acknowledged; {ext_note}"),
        ),
    }
}

fn read_cw2015(file: &File) -> Result<Measurement, String> {
    let voltage = read_word(file, CW2015_ADDRESS, 0x02).map_err(|error| error.to_string())?;
    let soc = read_word(file, CW2015_ADDRESS, 0x04).map_err(|error| error.to_string())?;
    Ok(("CW2015", "0x62".into(), f32::from(voltage) * 0.000305, Some(f32::from(soc) / 256.0)))
}

fn read_max17040(file: &File) -> Result<Measurement, String> {
    let voltage = read_word(file, MAX17040_ADDRESS, 0x02).map_err(|error| error.to_string())?;
    let soc = read_word(file, MAX17040_ADDRESS, 0x04).map_err(|error| error.to_string())?;
    Ok(("MAX17040", "0x36".into(), f32::from(voltage) * 1.25 / 1000.0 / 16.0, Some(f32::from(soc) / 256.0)))
}

fn unavailable(
    config: &Config,
    shutdown_policy: ShutdownPolicy,
    detectors: Vec<DetectorResult>,
    external_power: Option<bool>,
    note: String,
) -> PowerStatus {
    PowerStatus {
        available: false,
        gauge: None,
        gauge_address: None,
        battery_percent: None,
        battery_voltage_v: None,
        external_power,
        updated_at_unix: unix_now(),
        note: format!(
            "{note}; I2C={}, external_power_pin={}",
            config.i2c.device.display(),
            config.external_power.pin
        ),
        detectors,
        shutdown_policy,
    }
}

fn detector_name(detector: &str) -> &'static str {
    match detector {
        "cw2015" => "cw2015",
        "max17040" => "max17040",
        "x1202" => "x1202-max17040",
        "ina219" => "ina219",
        _ => "unknown",
    }
}

fn detector_address(detector: &str) -> String {
    match detector {
        "cw2015" => "0x62".into(),
        "ina219" => "0x40".into(),
        _ => "0x36".into(),
    }
}

fn unix_now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs()
}

fn load_operator_token(config: &ShutdownConfig) -> Result<Option<String>, String> {
    if !config.operator_enabled {
        return Ok(None);
    }
    let path = config.operator_token_file.trim();
    if path.is_empty() {
        return Err("shutdown.operator_enabled=true requires shutdown.operator_token_file".into());
    }
    let token = fs::read_to_string(path)
        .map_err(|err| format!("read shutdown.operator_token_file {path}: {err}"))?
        .trim()
        .to_string();
    if token.len() < 16 {
        return Err("shutdown.operator_token_file must contain at least 16 non-whitespace characters".into());
    }
    Ok(Some(token))
}

fn validate_config(config: &Config) -> Result<(), String> {
    if !(0.0..config.shutdown.application_quiesce_percent).contains(&config.shutdown.low_battery_percent)
        || !(config.shutdown.application_quiesce_percent..=100.0).contains(&config.shutdown.warning_percent)
    {
        return Err("shutdown thresholds require 0 < low_battery_percent < application_quiesce_percent <= warning_percent <= 100".into());
    }
    if (config.shutdown.enabled || config.shutdown.operator_enabled)
        && !config.shutdown.dry_run
        && config.shutdown.command.trim().is_empty()
    {
        return Err("shutdown actuation requires a non-empty shutdown.command (or dry_run=true)".into());
    }
    if config.mqtt.enabled {
        return Err("mqtt.enabled=true is refused: this build has no MQTT transport".into());
    }
    Ok(())
}

fn parse_config(path: Option<&str>) -> Result<(Config, Option<String>), String> {
    let path = path.unwrap_or("/etc/wainlux-pi/pi-health.toml");
    let source = fs::read_to_string(path).map_err(|error| format!("read {path}: {error}"))?;
    let config: Config = toml::from_str(&source).map_err(|error| format!("parse {path}: {error}"))?;
    validate_config(&config)?;
    let token = load_operator_token(&config.shutdown)?;
    Ok((config, token))
}

/// Evaluate automatic shutdown policy (ADR-035 + X1202 fail-safe rules).
fn evaluate_shutdown_trigger(
    status: &PowerStatus,
    cfg: &ShutdownConfig,
    mains_lost_elapsed: Option<Duration>,
) -> Option<String> {
    if !cfg.enabled {
        return None;
    }
    // Unreadable gauge while external power is explicitly lost -> blind fail-safe
    if status.external_power == Some(false) && !status.available {
        return Some("mains lost with unreadable fuel gauge (blind fail-safe)".into());
    }
    // Sustained mains loss beyond configured grace period
    if let Some(elapsed) = mains_lost_elapsed {
        if elapsed.as_secs() >= cfg.grace_secs {
            return Some(format!(
                "mains power lost for {}s (grace {}s)",
                elapsed.as_secs(),
                cfg.grace_secs
            ));
        }
    }
    // Battery below low_battery_percent while not on confirmed mains power
    if let Some(pct) = status.battery_percent {
        if status.external_power != Some(true) && pct < cfg.low_battery_percent {
            return Some(format!(
                "battery {pct:.1}% below low_battery_percent {:.1}%",
                cfg.low_battery_percent
            ));
        }
    }
    None
}

fn execute_shutdown_command(command: &str, dry_run: bool, reason: &str) {
    if dry_run {
        eprintln!("SPARE [dry-run]: would execute shutdown ({reason}): {command}");
        return;
    }
    let parts: Vec<&str> = command.split_whitespace().collect();
    let Some((prog, args)) = parts.split_first() else {
        eprintln!("SPARE: empty shutdown command; aborting actuation ({reason})");
        return;
    };
    eprintln!("SPARE: executing host shutdown ({reason}): {command}");
    match Command::new(prog).args(args).status() {
        Ok(status) => eprintln!("SPARE: shutdown command exited with {status}"),
        Err(err) => eprintln!("SPARE: failed to invoke '{prog}': {err}"),
    }
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

fn extract_bearer_token(request: &tiny_http::Request) -> Option<&str> {
    request
        .headers()
        .iter()
        .find(|h| h.field.as_str().as_str().eq_ignore_ascii_case("authorization"))
        .and_then(|h| h.value.as_str().strip_prefix("Bearer "))
        .map(str::trim)
}

fn respond(request: tiny_http::Request, status: u16, body: &[u8]) {
    let content_type = Header::from_bytes("Content-Type", "application/json; charset=utf-8").unwrap();
    let cache = Header::from_bytes("Cache-Control", "no-store").unwrap();
    let _ = request.respond(
        Response::from_data(body.to_vec())
            .with_status_code(status)
            .with_header(content_type)
            .with_header(cache),
    );
}

fn main() {
    if let Err(error) = run() {
        eprintln!("SPARE: {error}");
        std::process::exit(1);
    }
}

fn run() -> Result<(), String> {
    let mut args = std::env::args().skip(1);
    let mut config_path = None;
    let mut command = "serve";
    while let Some(argument) = args.next() {
        match argument.as_str() {
            "--config" => config_path = Some(args.next().ok_or("--config needs a path")?),
            "--help" => {
                println!("Usage: spare [--config /etc/wainlux-pi/pi-health.toml] [serve|status|capabilities]");
                return Ok(());
            }
            "serve" => command = "serve",
            "status" => command = "status",
            "capabilities" => command = "capabilities",
            other => return Err(format!("unknown argument: {other}")),
        }
    }
    let (config, operator_token) = parse_config(config_path.as_deref())?;
    if command == "status" {
        println!("{}", serde_json::to_string_pretty(&probe(&config)).unwrap());
        return Ok(());
    }
    if command == "capabilities" {
        println!(
            "{}",
            serde_json::to_string_pretty(&capabilities(&config)).unwrap()
        );
        return Ok(());
    }
    let initial = probe(&config);
    let state = Arc::new(RwLock::new(initial));
    let shutdown_in_progress = Arc::new(AtomicBool::new(false));

    let poll_state = state.clone();
    let poll_config = config.clone();
    let poll_shutdown_flag = shutdown_in_progress.clone();
    thread::spawn(move || {
        let mut mains_lost_since: Option<Instant> = None;
        loop {
            thread::sleep(Duration::from_secs(poll_config.server.poll_secs));
            let next = probe(&poll_config);
            if next.external_power == Some(false) {
                mains_lost_since.get_or_insert_with(Instant::now);
            } else if next.external_power == Some(true) {
                mains_lost_since = None;
            }
            let elapsed = mains_lost_since.map(|since| since.elapsed());
            if let Some(reason) = evaluate_shutdown_trigger(&next, &poll_config.shutdown, elapsed) {
                if !poll_shutdown_flag.swap(true, Ordering::SeqCst) {
                    execute_shutdown_command(
                        &poll_config.shutdown.command,
                        poll_config.shutdown.dry_run,
                        &reason,
                    );
                    if poll_config.shutdown.dry_run {
                        poll_shutdown_flag.store(false, Ordering::SeqCst);
                    }
                }
            }
            *poll_state.write().unwrap_or_else(|error| error.into_inner()) = next;
        }
    });

    let server = Server::http(&config.server.bind)
        .map_err(|error| format!("bind {}: {error}", config.server.bind))?;
    eprintln!(
        "SPARE listening on {} (policy_shutdown={}, operator_shutdown={}, dry_run={})",
        config.server.bind,
        config.shutdown.enabled,
        config.shutdown.operator_enabled,
        config.shutdown.dry_run
    );
    for request in server.incoming_requests() {
        match (request.method(), request.url()) {
            (Method::Get, "/health") | (Method::Get, "/api/power") => {
                let body = serde_json::to_vec(&*state.read().unwrap_or_else(|error| error.into_inner())).unwrap();
                respond(request, 200, &body);
            }
            (Method::Get, "/api/capabilities") => {
                let caps = capabilities(&config);
                respond(request, 200, &serde_json::to_vec(&caps).unwrap());
            }
            (Method::Post, "/api/shutdown") => {
                if !config.shutdown.operator_enabled {
                    respond(
                        request,
                        501,
                        br#"{"ok":false,"error":"operator shutdown is disabled in SPARE configuration"}"#,
                    );
                    continue;
                }
                let authorized = match (extract_bearer_token(&request), operator_token.as_deref()) {
                    (Some(given), Some(expected)) => constant_time_eq(given.as_bytes(), expected.as_bytes()),
                    _ => false,
                };
                if !authorized {
                    respond(
                        request,
                        401,
                        br#"{"ok":false,"error":"invalid or missing bearer token"}"#,
                    );
                    continue;
                }
                if shutdown_in_progress.swap(true, Ordering::SeqCst) {
                    respond(
                        request,
                        409,
                        br#"{"ok":false,"error":"shutdown already in progress"}"#,
                    );
                    continue;
                }
                let dry_run = config.shutdown.dry_run;
                let cmd = config.shutdown.command.clone();
                let flag = shutdown_in_progress.clone();
                let body = serde_json::json!({
                    "ok": true,
                    "dry_run": dry_run,
                    "message": if dry_run { "dry-run operator shutdown accepted" } else { "operator host shutdown scheduled" }
                });
                respond(request, 202, &serde_json::to_vec(&body).unwrap());
                thread::spawn(move || {
                    thread::sleep(Duration::from_secs(1));
                    execute_shutdown_command(&cmd, dry_run, "authenticated operator request");
                    if dry_run {
                        flag.store(false, Ordering::SeqCst);
                    }
                });
            }
            _ => respond(request, 404, br#"{"error":"not found"}"#),
        }
    }
    Ok(())
}

fn capabilities(config: &Config) -> serde_json::Value {
    let policy = build_shutdown_policy(config);
    serde_json::json!({
        "product":"SPARE",
        "component":"pi-health",
        "profile":config.profile,
        "version":env!("CARGO_PKG_VERSION"),
        "read_only":!(config.shutdown.enabled || config.shutdown.operator_enabled),
        "operator_shutdown_supported":config.shutdown.operator_enabled,
        "configured_detectors":config.i2c.detectors,
        "external_power_pin":config.external_power.pin,
        "external_power_active_high":config.external_power.active_high,
        "shutdown_policy":policy,
        "mqtt_plan": {
            "enabled": config.mqtt.enabled,
            "supported_by_this_build": false,
            "broker_configured": !config.mqtt.broker_url.trim().is_empty(),
            "topic_prefix": config.mqtt.topic_prefix
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_config() -> Config {
        let source = r#"
profile = "generic"
[server]
bind = "127.0.0.1:8093"
[i2c]
detectors = ["max17040"]
[external_power]
pin = -1
[shutdown]
enabled = false
application_quiesce_percent = 50.0
warning_percent = 60.0
low_battery_percent = 25.0
"#;
        toml::from_str(source).unwrap()
    }

    #[test]
    fn gpio_ioctl_struct_sizes_match_linux_abi() {
        assert_eq!(std::mem::size_of::<GpioHandleRequest>(), 364);
        assert_eq!(std::mem::size_of::<GpioHandleData>(), 64);
    }

    #[test]
    fn detector_models_are_distinct() {
        assert_eq!(detector_name("cw2015"), "cw2015");
        assert_eq!(detector_name("max17040"), "max17040");
        assert_eq!(detector_name("x1202"), "x1202-max17040");
        assert_eq!(detector_address("cw2015"), "0x62");
        assert_eq!(detector_address("max17040"), "0x36");
    }

    #[test]
    fn shutdown_thresholds_are_ordered() {
        let config = sample_config();
        assert!(validate_config(&config).is_ok());
        assert!(config.shutdown.low_battery_percent < config.shutdown.application_quiesce_percent);
        assert!(config.shutdown.application_quiesce_percent <= config.shutdown.warning_percent);
    }

    #[test]
    fn actuation_requires_command_unless_dry_run() {
        let mut config = sample_config();
        config.shutdown.enabled = true;
        assert!(validate_config(&config).is_err());

        config.shutdown.dry_run = true;
        assert!(validate_config(&config).is_ok());

        config.shutdown.dry_run = false;
        config.shutdown.command = "/usr/bin/systemctl poweroff".into();
        assert!(validate_config(&config).is_ok());
    }

    #[test]
    fn mqtt_is_refused_until_a_transport_exists() {
        let mut config = sample_config();
        config.mqtt.enabled = true;
        assert!(validate_config(&config).unwrap_err().contains("mqtt.enabled=true is refused"));
    }

    #[test]
    fn policy_triggers_on_low_battery_grace_and_blind_mains_loss() {
        let mut cfg = sample_config();
        cfg.shutdown.enabled = true;
        cfg.shutdown.command = "/usr/bin/systemctl poweroff".into();
        cfg.shutdown.grace_secs = 600;
        cfg.shutdown.low_battery_percent = 25.0;

        let mut st = PowerStatus {
            available: true,
            gauge: Some("MAX17040"),
            gauge_address: Some("0x36".into()),
            battery_percent: Some(20.0),
            battery_voltage_v: Some(3.6),
            external_power: Some(true),
            updated_at_unix: 0,
            note: String::new(),
            detectors: vec![],
            shutdown_policy: build_shutdown_policy(&cfg),
        };
        // On confirmed mains power, low battery does not trigger shutdown
        assert!(evaluate_shutdown_trigger(&st, &cfg.shutdown, None).is_none());

        // On battery (or unknown external power), low battery triggers shutdown
        st.external_power = Some(false);
        assert!(evaluate_shutdown_trigger(&st, &cfg.shutdown, Some(Duration::from_secs(10))).is_some());

        // Healthy battery on mains loss waits until grace_secs elapses
        st.battery_percent = Some(80.0);
        assert!(evaluate_shutdown_trigger(&st, &cfg.shutdown, Some(Duration::from_secs(599))).is_none());
        assert!(evaluate_shutdown_trigger(&st, &cfg.shutdown, Some(Duration::from_secs(600))).is_some());

        // Blind fail-safe: mains lost + unreadable gauge triggers immediately
        st.available = false;
        st.battery_percent = None;
        assert!(evaluate_shutdown_trigger(&st, &cfg.shutdown, Some(Duration::from_secs(1))).is_some());
    }

    #[test]
    fn constant_time_token_comparison() {
        assert!(constant_time_eq(b"0123456789abcdef", b"0123456789abcdef"));
        assert!(!constant_time_eq(b"0123456789abcdef", b"0123456789abcdeF"));
        assert!(!constant_time_eq(b"short", b"longer"));
    }
}

use serde::{Deserialize, Serialize};
use std::fs::File;
use std::io;
use std::os::fd::AsRawFd;
use std::path::PathBuf;
use std::sync::{Arc, RwLock};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tiny_http::{Header, Method, Response, Server};

const I2C_RDWR: libc::c_ulong = 0x0707;
const CW2015_ADDRESS: u16 = 0x62;
const MAX17040_ADDRESS: u16 = 0x36;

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
}

#[derive(Clone, Deserialize)]
struct ShutdownConfig {
    #[serde(default)]
    enabled: bool,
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

fn probe(config: &Config) -> PowerStatus {
    let mut detectors = Vec::new();
    let shutdown_policy = ShutdownPolicy {
        enabled: config.shutdown.enabled,
        supported_by_this_build: false,
        configured_command_present: !config.shutdown.command.trim().is_empty(),
        grace_secs: config.shutdown.grace_secs,
        low_battery_percent: config.shutdown.low_battery_percent,
        warning_percent: config.shutdown.warning_percent,
        application_quiesce_percent: config.shutdown.application_quiesce_percent,
    };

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
            return unavailable(config, shutdown_policy, detectors, format!("cannot open {}: {error}", config.i2c.device.display()));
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
            external_power: None,
            updated_at_unix: unix_now(),
            note: format!(
                "{gauge} present; external-power pin {}",
                if config.external_power.pin < 0 {
                    "is not configured".to_string()
                } else {
                    format!("{} is configured but GPIO read is not implemented", config.external_power.pin)
                }
            ),
            detectors,
            shutdown_policy,
        },
        None => unavailable(config, shutdown_policy, detectors, "No configured fuel-gauge detector acknowledged".into()),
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

fn unavailable(config: &Config, shutdown_policy: ShutdownPolicy, detectors: Vec<DetectorResult>, note: String) -> PowerStatus {
    PowerStatus {
        available: false,
        gauge: None,
        gauge_address: None,
        battery_percent: None,
        battery_voltage_v: None,
        external_power: None,
        updated_at_unix: unix_now(),
        note: format!("{note}; I2C={}, external_power_pin={}", config.i2c.device.display(), config.external_power.pin),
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

fn parse_config(path: Option<&str>) -> Result<Config, String> {
    let path = path.unwrap_or("/etc/wainlux-pi/pi-health.toml");
    let source = std::fs::read_to_string(path).map_err(|error| format!("read {path}: {error}"))?;
    let config: Config = toml::from_str(&source).map_err(|error| format!("parse {path}: {error}"))?;
    if config.shutdown.enabled {
        return Err("shutdown.enabled=true is refused: this read-only build has no shutdown actuator".into());
    }
    if !(0.0..config.shutdown.application_quiesce_percent).contains(&config.shutdown.low_battery_percent)
        || !(config.shutdown.application_quiesce_percent..=100.0).contains(&config.shutdown.warning_percent)
    {
        return Err("shutdown thresholds require 0 < low_battery_percent < application_quiesce_percent <= warning_percent <= 100".into());
    }
    if config.mqtt.enabled {
        return Err("mqtt.enabled=true is refused: this read-only build has no MQTT transport".into());
    }
    Ok(config)
}

fn respond(request: tiny_http::Request, status: u16, body: &[u8]) {
    let content_type = Header::from_bytes("Content-Type", "application/json; charset=utf-8").unwrap();
    let cache = Header::from_bytes("Cache-Control", "no-store").unwrap();
    let _ = request.respond(Response::from_data(body.to_vec()).with_status_code(status).with_header(content_type).with_header(cache));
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
    let config = parse_config(config_path.as_deref())?;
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
    let poll_state = state.clone();
    let poll_config = config.clone();
    thread::spawn(move || loop {
        thread::sleep(Duration::from_secs(poll_config.server.poll_secs));
        let next = probe(&poll_config);
        *poll_state.write().unwrap_or_else(|error| error.into_inner()) = next;
    });

    let server = Server::http(&config.server.bind).map_err(|error| format!("bind {}: {error}", config.server.bind))?;
    eprintln!("SPARE listening on {}", config.server.bind);
    for request in server.incoming_requests() {
        match (request.method(), request.url()) {
            (Method::Get, "/health") | (Method::Get, "/api/power") => {
                let body = serde_json::to_vec(&*state.read().unwrap_or_else(|error| error.into_inner())).unwrap();
                respond(request, 200, &body);
            }
            (Method::Get, "/api/capabilities") => {
                let capabilities = capabilities(&config);
                respond(request, 200, &serde_json::to_vec(&capabilities).unwrap());
            }
            _ => respond(request, 404, br#"{"error":"not found"}"#),
        }
    }
    Ok(())
}

fn capabilities(config: &Config) -> serde_json::Value {
    serde_json::json!({
        "product":"SPARE",
        "component":"pi-health",
        "profile":config.profile,
        "version":env!("CARGO_PKG_VERSION"),
        "read_only":true,
        "configured_detectors":config.i2c.detectors,
        "external_power_pin":config.external_power.pin,
        "external_power_active_high":config.external_power.active_high,
        "shutdown_policy":ShutdownPolicy {
            enabled:config.shutdown.enabled,
            supported_by_this_build:false,
            configured_command_present:!config.shutdown.command.trim().is_empty(),
            grace_secs:config.shutdown.grace_secs,
            low_battery_percent: config.shutdown.low_battery_percent,
            warning_percent: config.shutdown.warning_percent,
            application_quiesce_percent: config.shutdown.application_quiesce_percent
        },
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
        let config: Config = toml::from_str(source).unwrap();
        assert!(config.shutdown.low_battery_percent < config.shutdown.application_quiesce_percent);
        assert!(config.shutdown.application_quiesce_percent <= config.shutdown.warning_percent);
    }
}

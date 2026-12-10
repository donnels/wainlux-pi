use std::f32::consts::PI;
use std::fs;
use std::process::Command;

const DEFAULT_DEVICE: &str = "plughw:CARD=wm8960soundcard,DEV=0";
const SAMPLE_RATE: u32 = 48_000;
const DEFAULT_HZ: u32 = 1_000;
const DEFAULT_MILLIS: u32 = 250;
const PEAK: i16 = 12_000;
const PATH: &str = "/tmp/wainlux-hat-beep.wav";
const WARBLE_HZ: u32 = 4;
const CUE_MILLIS: u32 = 2_000;
const CUE_LEAD_S: f32 = 0.05;
// Twice the browser cue levels: the HAT speaker is quieter than a phone or laptop.
const CUE_GAIN: f32 = 2.0;
const DTMF_HZ: [[f32; 2]; 10] = [
    [941.0, 1336.0],
    [697.0, 1209.0],
    [697.0, 1336.0],
    [697.0, 1477.0],
    [770.0, 1209.0],
    [770.0, 1336.0],
    [770.0, 1477.0],
    [852.0, 1209.0],
    [852.0, 1336.0],
    [852.0, 1477.0],
];

fn main() {
    if let Err(error) = run() {
        eprintln!("hat-audio-beep: {error}");
        std::process::exit(1);
    }
}

fn run() -> Result<(), String> {
    let mut device = DEFAULT_DEVICE.to_string();
    let mut hz = DEFAULT_HZ;
    let mut millis = DEFAULT_MILLIS;
    let mut cue = None;
    let mut rate = 8_000;
    let mut args = std::env::args().skip(1);
    while let Some(argument) = args.next() {
        match argument.as_str() {
            "--device" => device = args.next().ok_or("--device needs a value")?,
            "--hz" => {
                hz = args
                    .next()
                    .ok_or("--hz needs a value")?
                    .parse()
                    .map_err(|_| "--hz must be an integer".to_string())?;
            }
            "--millis" => {
                millis = args
                    .next()
                    .ok_or("--millis needs a value")?
                    .parse()
                    .map_err(|_| "--millis must be an integer".to_string())?;
            }
            "--sync-cue" => cue = Some(args.next().ok_or("--sync-cue needs six digits")?),
            "--rate" => {
                rate = args
                    .next()
                    .ok_or("--rate needs a value")?
                    .parse()
                    .map_err(|_| "--rate must be an integer".to_string())?;
            }
            "--help" => {
                println!("Usage: hat-audio-beep [--device ALSA_DEVICE] [--hz 100..10000] [--millis 50..1000]\n       hat-audio-beep --sync-cue DDDDDD [--rate 8000|16000] [--device ALSA_DEVICE]");
                return Ok(());
            }
            other => return Err(format!("unknown argument: {other}")),
        }
    }
    if !(100..=10_000).contains(&hz) {
        return Err("--hz must be 100..=10000".into());
    }
    if !(50..=1_000).contains(&millis) {
        return Err("--millis must be 50..=1000".into());
    }
    if device.is_empty() {
        return Err("--device cannot be empty".into());
    }
    if let Some(digits) = cue {
        if digits.len() != 6 || !digits.bytes().all(|byte| byte.is_ascii_digit()) {
            return Err("--sync-cue must be six decimal digits".into());
        }
        if rate != 8_000 && rate != 16_000 {
            return Err("--rate must be 8000 or 16000".into());
        }
        configure_wm8960_output()?;
        return play(&device, &wav_sync_cue(&digits, rate), &format!("sync cue digits={digits} rate={rate} millis={CUE_MILLIS}"));
    }

    configure_wm8960_output()?;
    let wav = wav_warble(hz, millis);
    play(
        &device,
        &wav,
        &format!(
            "low_hz={} high_hz={} warble_hz={WARBLE_HZ} millis={millis} frames={}",
            hz * 4 / 5,
            hz * 6 / 5,
            wav.len().saturating_sub(44) / 4
        ),
    )
}

fn play(device: &str, wav: &[u8], summary: &str) -> Result<(), String> {
    fs::write(PATH, wav).map_err(|error| format!("write {PATH}: {error}"))?;
    let status = Command::new("aplay")
        .args(["-q", "-D", device, PATH])
        .status()
        .map_err(|error| format!("start aplay: {error}"));
    let _ = fs::remove_file(PATH);
    let status = status?;
    if !status.success() {
        return Err(format!("aplay failed with {status}"));
    }
    println!("played: device={device} {summary}");
    Ok(())
}

fn configure_wm8960_output() -> Result<(), String> {
    let controls = [
        ("Playback Volume", "255,255"),
        ("Speaker AC Volume", "4"),
        ("Speaker DC Volume", "4"),
        ("Left Output Mixer PCM Playback Switch", "on"),
        ("Right Output Mixer PCM Playback Switch", "on"),
    ];
    for (name, value) in controls {
        let output = Command::new("amixer")
            .args([
                "-c",
                "wm8960soundcard",
                "cset",
                &format!("name={name}"),
                value,
            ])
            .output()
            .map_err(|error| format!("configure {name}: {error}"))?;
        if !output.status.success() {
            return Err(format!(
                "configure {name}={value} failed: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            ));
        }
    }
    Ok(())
}

fn warble_frequency(base_hz: u32, frame: usize) -> f32 {
    let modulation =
        (2.0 * PI * WARBLE_HZ as f32 * frame as f32 / SAMPLE_RATE as f32).sin();
    base_hz as f32 * (1.0 + 0.2 * modulation)
}

fn stereo_s16_wav_header(rate: u32, frames: usize) -> Vec<u8> {
    let data_bytes = frames * 4;
    let mut wav = Vec::with_capacity(44 + data_bytes);
    wav.extend_from_slice(b"RIFF");
    wav.extend_from_slice(&(36 + data_bytes as u32).to_le_bytes());
    wav.extend_from_slice(b"WAVEfmt ");
    wav.extend_from_slice(&16_u32.to_le_bytes());
    wav.extend_from_slice(&1_u16.to_le_bytes());
    wav.extend_from_slice(&2_u16.to_le_bytes());
    wav.extend_from_slice(&rate.to_le_bytes());
    wav.extend_from_slice(&(rate * 4).to_le_bytes());
    wav.extend_from_slice(&4_u16.to_le_bytes());
    wav.extend_from_slice(&16_u16.to_le_bytes());
    wav.extend_from_slice(b"data");
    wav.extend_from_slice(&(data_bytes as u32).to_le_bytes());
    wav
}

/// Same layout as the browser cue: 880/660/880 Hz preamble, then six DTMF digits.
fn cue_tones(digits: &str) -> Vec<(f32, f32, f32, f32)> {
    let mut tones = Vec::new();
    for (offset, hz) in [(0.0, 880.0), (0.22, 660.0), (0.44, 880.0)] {
        tones.push((hz, CUE_LEAD_S + offset, 0.12, 0.18 * CUE_GAIN));
    }
    for (index, digit) in digits.bytes().enumerate() {
        let start = CUE_LEAD_S + 0.70 + index as f32 * 0.22;
        for hz in DTMF_HZ[(digit - b'0') as usize] {
            tones.push((hz, start, 0.14, 0.075 * CUE_GAIN));
        }
    }
    tones
}

fn envelope(t: f32, duration: f32, level: f32) -> f32 {
    if t < 0.0 || t >= duration {
        0.0
    } else if t < 0.015 {
        level * t / 0.015
    } else if t > duration - 0.025 {
        level * (duration - t) / 0.025
    } else {
        level
    }
}

fn wav_sync_cue(digits: &str, rate: u32) -> Vec<u8> {
    let frames = rate as usize * CUE_MILLIS as usize / 1_000;
    let tones = cue_tones(digits);
    let mut wav = stereo_s16_wav_header(rate, frames);
    for index in 0..frames {
        let t = index as f32 / rate as f32;
        let value: f32 = tones
            .iter()
            .map(|&(hz, start, duration, level)| envelope(t - start, duration, level) * (2.0 * PI * hz * (t - start)).sin())
            .sum();
        let sample = (value.clamp(-1.0, 1.0) * i16::MAX as f32).round() as i16;
        wav.extend_from_slice(&sample.to_le_bytes());
        wav.extend_from_slice(&sample.to_le_bytes());
    }
    wav
}

fn wav_warble(hz: u32, millis: u32) -> Vec<u8> {
    let frames = SAMPLE_RATE as usize * millis as usize / 1_000;
    let mut wav = stereo_s16_wav_header(SAMPLE_RATE, frames);
    let mut phase = 0.0_f32;
    for index in 0..frames {
        let frame_hz = warble_frequency(hz, index);
        phase += 2.0 * PI * frame_hz / SAMPLE_RATE as f32;
        let sample = (phase.sin() * PEAK as f32)
            .round() as i16;
        wav.extend_from_slice(&sample.to_le_bytes());
        wav.extend_from_slice(&sample.to_le_bytes());
    }
    wav
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generates_stereo_pcm_wav() {
        let wav = wav_warble(1_000, 100);
        assert_eq!(&wav[0..4], b"RIFF");
        assert_eq!(&wav[8..12], b"WAVE");
        assert_eq!(
            u32::from_le_bytes(wav[40..44].try_into().unwrap()) as usize,
            SAMPLE_RATE as usize / 10 * 4
        );
    }

    #[test]
    fn warble_is_non_silent_and_bounded() {
        let wav = wav_warble(DEFAULT_HZ, DEFAULT_MILLIS);
        assert!(wav[44..].chunks_exact(2).any(|sample| {
            i16::from_le_bytes(sample.try_into().unwrap()) != 0
        }));
        assert!(wav.len() <= 44 + SAMPLE_RATE as usize * 4);
    }

    #[test]
    fn sync_cue_matches_the_browser_layout() {
        let tones = cue_tones("123450");
        assert_eq!(tones.len(), 3 + 12);
        assert_eq!(tones[0].0, 880.0);
        assert_eq!(tones[1].0, 660.0);
        assert!((tones[2].1 - (CUE_LEAD_S + 0.44)).abs() < 1e-6);
        assert_eq!((tones[3].0, tones[4].0), (697.0, 1209.0));
        assert_eq!((tones[13].0, tones[14].0), (941.0, 1336.0));
        let last_end = tones.iter().map(|tone| tone.1 + tone.2).fold(0.0, f32::max);
        assert!(last_end < CUE_MILLIS as f32 / 1_000.0);
    }

    #[test]
    fn sync_cue_is_two_seconds_at_the_capture_rate() {
        let wav = wav_sync_cue("000000", 8_000);
        assert_eq!(u32::from_le_bytes(wav[24..28].try_into().unwrap()), 8_000);
        assert_eq!(wav.len(), 44 + 16_000 * 4);
        let silent_lead = &wav[44..44 + 300 * 4];
        assert!(silent_lead.iter().all(|byte| *byte == 0));
        assert!(wav[44..].chunks_exact(2).any(|sample| i16::from_le_bytes(sample.try_into().unwrap()).abs() > 5_000));
    }

    #[test]
    fn warble_alternates_around_the_requested_frequency() {
        let quarter_cycle = SAMPLE_RATE as usize / WARBLE_HZ as usize / 4;
        let base = warble_frequency(1_000, 0);
        let high = warble_frequency(1_000, quarter_cycle);
        let low = warble_frequency(1_000, quarter_cycle * 3);
        assert_eq!(base, 1_000.0);
        assert!((high - 1_200.0).abs() < 0.01);
        assert!((low - 800.0).abs() < 0.01);
    }
}

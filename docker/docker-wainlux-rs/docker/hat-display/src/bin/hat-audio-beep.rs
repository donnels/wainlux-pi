use std::f32::consts::PI;
use std::fs;
use std::process::Command;

const DEFAULT_DEVICE: &str = "plughw:CARD=wm8960soundcard,DEV=0";
const SAMPLE_RATE: u32 = 48_000;
const DEFAULT_HZ: u32 = 1_000;
const DEFAULT_MILLIS: u32 = 250;
const PEAK: i16 = 6_000;
const PATH: &str = "/tmp/wainlux-hat-beep.wav";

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
            "--help" => {
                println!("Usage: hat-audio-beep [--device ALSA_DEVICE] [--hz 100..10000] [--millis 50..1000]");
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

    let wav = wav_sine(hz, millis);
    fs::write(PATH, &wav).map_err(|error| format!("write {PATH}: {error}"))?;
    let status = Command::new("aplay")
        .args(["-D", &device, PATH])
        .status()
        .map_err(|error| format!("start aplay: {error}"));
    let _ = fs::remove_file(PATH);
    let status = status?;
    if !status.success() {
        return Err(format!("aplay failed with {status}"));
    }
    println!("played: device={device} hz={hz} millis={millis} frames={}", wav.len().saturating_sub(44) / 4);
    Ok(())
}

fn wav_sine(hz: u32, millis: u32) -> Vec<u8> {
    let frames = SAMPLE_RATE as usize * millis as usize / 1_000;
    let data_bytes = frames * 4;
    let mut wav = Vec::with_capacity(44 + data_bytes);
    wav.extend_from_slice(b"RIFF");
    wav.extend_from_slice(&(36 + data_bytes as u32).to_le_bytes());
    wav.extend_from_slice(b"WAVEfmt ");
    wav.extend_from_slice(&16_u32.to_le_bytes());
    wav.extend_from_slice(&1_u16.to_le_bytes());
    wav.extend_from_slice(&2_u16.to_le_bytes());
    wav.extend_from_slice(&SAMPLE_RATE.to_le_bytes());
    wav.extend_from_slice(&(SAMPLE_RATE * 4).to_le_bytes());
    wav.extend_from_slice(&4_u16.to_le_bytes());
    wav.extend_from_slice(&16_u16.to_le_bytes());
    wav.extend_from_slice(b"data");
    wav.extend_from_slice(&(data_bytes as u32).to_le_bytes());
    for index in 0..frames {
        let sample = ((2.0 * PI * hz as f32 * index as f32 / SAMPLE_RATE as f32).sin()
            * PEAK as f32)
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
        let wav = wav_sine(1_000, 100);
        assert_eq!(&wav[0..4], b"RIFF");
        assert_eq!(&wav[8..12], b"WAVE");
        assert_eq!(
            u32::from_le_bytes(wav[40..44].try_into().unwrap()) as usize,
            SAMPLE_RATE as usize / 10 * 4
        );
    }

    #[test]
    fn tone_is_non_silent_and_bounded() {
        let wav = wav_sine(DEFAULT_HZ, DEFAULT_MILLIS);
        assert!(wav[44..].chunks_exact(2).any(|sample| {
            i16::from_le_bytes(sample.try_into().unwrap()) != 0
        }));
        assert!(wav.len() <= 44 + SAMPLE_RATE as usize * 4);
    }
}

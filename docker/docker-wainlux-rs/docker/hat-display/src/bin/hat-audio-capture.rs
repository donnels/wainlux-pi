use std::fs;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

const DEFAULT_DEVICE: &str = "hw:CARD=wm8960soundcard,DEV=0";
const DEFAULT_SECONDS: u64 = 2;
const MAX_SECONDS: u64 = 10;
const MIN_SETTLED_RMS: f64 = 250_000.0;
const DEFAULT_RECORD_RATE: u32 = 8_000;
const MAX_RECORD_SECONDS: u64 = 4_000;

fn main() {
    if let Err(error) = run() {
        eprintln!("hat-audio-capture: {error}");
        std::process::exit(1);
    }
}

fn run() -> Result<(), String> {
    let mut args = std::env::args().skip(1);
    let mut seconds = DEFAULT_SECONDS;
    let mut device = DEFAULT_DEVICE.to_string();
    let mut keep = None;
    let mut record = None;
    let mut max_seconds = None;
    let mut rate = DEFAULT_RECORD_RATE;
    while let Some(argument) = args.next() {
        match argument.as_str() {
            "--seconds" => {
                seconds = args
                    .next()
                    .ok_or("--seconds needs a value")?
                    .parse()
                    .map_err(|_| "--seconds must be an integer".to_string())?;
            }
            "--device" => device = args.next().ok_or("--device needs a value")?,
            "--keep" => keep = Some(PathBuf::from(args.next().ok_or("--keep needs a path")?)),
            "--record" => record = Some(PathBuf::from(args.next().ok_or("--record needs a path")?)),
            "--max-seconds" => {
                max_seconds = Some(
                    args.next()
                        .ok_or("--max-seconds needs a value")?
                        .parse::<u64>()
                        .map_err(|_| "--max-seconds must be an integer".to_string())?,
                );
            }
            "--rate" => {
                rate = args
                    .next()
                    .ok_or("--rate needs a value")?
                    .parse()
                    .map_err(|_| "--rate must be an integer".to_string())?;
            }
            "--help" => {
                println!(
                    "Usage: hat-audio-capture [--seconds 1..{MAX_SECONDS}] [--device ALSA_DEVICE] [--keep WAV_PATH]\n       hat-audio-capture --record WAV_PATH --max-seconds 1..{MAX_RECORD_SECONDS} [--rate 8000|16000] [--device ALSA_DEVICE]\n\nRecord mode writes mono 16-bit PCM until stdin closes or the limit is reached."
                );
                return Ok(());
            }
            other => return Err(format!("unknown argument: {other}")),
        }
    }
    if device.is_empty() {
        return Err("--device cannot be empty".into());
    }
    if let Some(path) = record {
        let max_seconds = max_seconds.ok_or("--record needs --max-seconds")?;
        if max_seconds == 0 || max_seconds > MAX_RECORD_SECONDS {
            return Err(format!("--max-seconds must be 1..={MAX_RECORD_SECONDS}"));
        }
        if rate != 8_000 && rate != 16_000 {
            return Err("--rate must be 8000 or 16000".into());
        }
        return record_until_stdin_closes(&device, &path, max_seconds, rate);
    }
    if seconds == 0 || seconds > MAX_SECONDS {
        return Err(format!("--seconds must be 1..={MAX_SECONDS}"));
    }

    let path = keep
        .clone()
        .unwrap_or_else(|| PathBuf::from("/tmp/wainlux-hat-capture.wav"));
    configure_wm8960_capture()?;
    let status = Command::new("arecord")
        .args([
            "-D",
            &device,
            "-f",
            "S32_LE",
            "-r",
            "16000",
            "-c",
            "2",
            "-t",
            "wav",
            "-d",
            &seconds.to_string(),
            path.to_str().ok_or("capture path is not UTF-8")?,
        ])
        .status()
        .map_err(|error| format!("start arecord: {error}"))?;
    if !status.success() {
        return Err(format!("arecord failed with {status}"));
    }

    let result = analyze_wav(&fs::read(&path).map_err(|error| format!("read {}: {error}", path.display()))?);
    if keep.is_none() {
        fs::remove_file(&path).map_err(|error| format!("remove {}: {error}", path.display()))?;
    }
    let summary = result?;
    println!(
        "capture: device={device} channels={} rate={} bits={} frames={} bytes={}",
        summary.channels, summary.rate, summary.bits, summary.frames, summary.data_bytes
    );
    for (index, channel) in summary.channels_summary.iter().enumerate() {
        println!(
            "channel={index} peak={} rms={:.1} settled_rms={:.1} nonzero={}/{}",
            channel.peak, channel.rms, channel.settled_rms, channel.nonzero, summary.frames
        );
    }
    validate_channels(&summary)?;
    Ok(())
}

fn unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

fn mono_s16_wav_header(rate: u32, data_bytes: u32) -> [u8; 44] {
    let mut header = [0_u8; 44];
    header[0..4].copy_from_slice(b"RIFF");
    header[4..8].copy_from_slice(&(36 + data_bytes).to_le_bytes());
    header[8..16].copy_from_slice(b"WAVEfmt ");
    header[16..20].copy_from_slice(&16_u32.to_le_bytes());
    header[20..22].copy_from_slice(&1_u16.to_le_bytes());
    header[22..24].copy_from_slice(&1_u16.to_le_bytes());
    header[24..28].copy_from_slice(&rate.to_le_bytes());
    header[28..32].copy_from_slice(&(rate * 2).to_le_bytes());
    header[32..34].copy_from_slice(&2_u16.to_le_bytes());
    header[34..36].copy_from_slice(&16_u16.to_le_bytes());
    header[36..40].copy_from_slice(b"data");
    header[40..44].copy_from_slice(&data_bytes.to_le_bytes());
    header
}

fn downmix_stereo_s16(frames: &[u8], mono: &mut Vec<u8>) {
    for frame in frames.chunks_exact(4) {
        let left = i16::from_le_bytes([frame[0], frame[1]]) as i32;
        let right = i16::from_le_bytes([frame[2], frame[3]]) as i32;
        mono.extend_from_slice(&(((left + right) / 2) as i16).to_le_bytes());
    }
}

/// Records until stdin reaches EOF, so the parent stops it by closing the pipe (or by exiting).
/// The WM8960 opens capture and playback with one shared format, so capture uses S16 like the cue player.
fn record_until_stdin_closes(device: &str, path: &PathBuf, max_seconds: u64, rate: u32) -> Result<(), String> {
    configure_wm8960_capture()?;
    let mut file = fs::File::create(path).map_err(|error| format!("create {}: {error}", path.display()))?;
    file.write_all(&mono_s16_wav_header(rate, 0))
        .map_err(|error| format!("write {}: {error}", path.display()))?;
    let mut child = Command::new("arecord")
        .args(["-q", "-D", device, "-f", "S16_LE", "-r", &rate.to_string(), "-c", "2", "-t", "raw"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .spawn()
        .map_err(|error| format!("start arecord: {error}"))?;
    let mut pcm = child.stdout.take().ok_or("arecord stdout is unavailable")?;
    let stop = Arc::new(AtomicBool::new(false));
    {
        let stop = stop.clone();
        std::thread::spawn(move || {
            let mut sink = [0_u8; 64];
            let mut stdin = std::io::stdin();
            while matches!(stdin.read(&mut sink), Ok(count) if count > 0) {}
            stop.store(true, Ordering::SeqCst);
        });
    }
    let max_frames = max_seconds * rate as u64;
    let mut frames = 0_u64;
    // A large read drains the pipe on the first call, which keeps the start-time estimate close.
    let mut buffer = vec![0_u8; 65_536];
    let mut pending = Vec::new();
    let mut mono = Vec::with_capacity(32_768);
    let mut started = false;
    let result = loop {
        if stop.load(Ordering::SeqCst) {
            break Ok("stopped");
        }
        let count = match pcm.read(&mut buffer) {
            Ok(0) => break Ok("arecord ended"),
            Ok(count) => count,
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(error) => break Err(format!("read arecord: {error}")),
        };
        pending.extend_from_slice(&buffer[..count]);
        let available = (pending.len() / 4) as u64;
        let take = available.min(max_frames - frames);
        if !started && take > 0 {
            let started_unix_ms = unix_ms().saturating_sub(available * 1_000 / rate as u64);
            println!("started_unix_ms={started_unix_ms}");
            let _ = std::io::stdout().flush();
            started = true;
        }
        mono.clear();
        downmix_stereo_s16(&pending[..take as usize * 4], &mut mono);
        if let Err(error) = file.write_all(&mono) {
            break Err(format!("write {}: {error}", path.display()));
        }
        frames += take;
        pending.drain(..available as usize * 4);
        if frames >= max_frames {
            break Ok("max_seconds");
        }
    };
    let _ = child.kill();
    let _ = child.wait();
    let data_bytes = (frames * 2) as u32;
    file.seek(SeekFrom::Start(0))
        .and_then(|_| file.write_all(&mono_s16_wav_header(rate, data_bytes)))
        .and_then(|_| file.sync_all())
        .map_err(|error| format!("finalize {}: {error}", path.display()))?;
    let reason = result?;
    if frames == 0 {
        return Err(format!("arecord produced no audio ({reason})"));
    }
    println!(
        "recorded frames={frames} seconds={:.3} bytes={} reason={reason}",
        frames as f64 / rate as f64,
        data_bytes + 44
    );
    Ok(())
}

#[derive(Debug, PartialEq)]
struct CaptureSummary {
    channels: u16,
    rate: u32,
    bits: u16,
    frames: usize,
    data_bytes: usize,
    channels_summary: Vec<ChannelSummary>,
}

#[derive(Debug, PartialEq)]
struct ChannelSummary {
    peak: u32,
    rms: f64,
    settled_rms: f64,
    nonzero: usize,
}

fn configure_wm8960_capture() -> Result<(), String> {
    let controls = [
        ("Capture Volume", "45,45"),
        ("Capture Switch", "on,on"),
        ("Left Input Boost Mixer LINPUT1 Volume", "2"),
        ("Right Input Boost Mixer RINPUT1 Volume", "2"),
        ("Left Boost Mixer LINPUT1 Switch", "on"),
        ("Right Boost Mixer RINPUT1 Switch", "on"),
        ("Left Input Mixer Boost Switch", "on"),
        ("Right Input Mixer Boost Switch", "on"),
        ("ADC PCM Capture Volume", "195,195"),
        ("ADC Data Output Select", "Left Data = Left ADC; Right Data = Right ADC"),
    ];
    for (name, value) in controls {
        let output = Command::new("amixer")
            .args(["-c", "wm8960soundcard", "cset", &format!("name={name}"), value])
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

fn analyze_wav(bytes: &[u8]) -> Result<CaptureSummary, String> {
    if bytes.len() < 44 || &bytes[0..4] != b"RIFF" || &bytes[8..12] != b"WAVE" {
        return Err("arecord did not produce a RIFF/WAVE file".into());
    }

    let mut cursor = 12;
    let mut format = None;
    let mut data = None;
    while cursor + 8 <= bytes.len() {
        let chunk_id = &bytes[cursor..cursor + 4];
        let size = u32::from_le_bytes(
            bytes[cursor + 4..cursor + 8]
                .try_into()
                .expect("WAV chunk length"),
        ) as usize;
        let start = cursor + 8;
        let end = start.saturating_add(size);
        if end > bytes.len() {
            return Err("truncated WAV chunk".into());
        }
        match chunk_id {
            b"fmt " => format = Some((start, end)),
            b"data" => data = Some((start, end)),
            _ => {}
        }
        cursor = end + (size % 2);
    }

    let (format_start, format_end) = format.ok_or("WAV format chunk is missing")?;
    if format_end - format_start < 16 {
        return Err("WAV format chunk is too short".into());
    }
    let format_bytes = &bytes[format_start..format_end];
    let encoding = u16::from_le_bytes(format_bytes[0..2].try_into().unwrap());
    let channels = u16::from_le_bytes(format_bytes[2..4].try_into().unwrap());
    let rate = u32::from_le_bytes(format_bytes[4..8].try_into().unwrap());
    let block_align = u16::from_le_bytes(format_bytes[12..14].try_into().unwrap());
    let bits = u16::from_le_bytes(format_bytes[14..16].try_into().unwrap());
    if encoding != 1 || channels == 0 || bits != 32 || block_align as usize != channels as usize * 4 {
        return Err(format!(
            "expected PCM 32-bit audio; got encoding={encoding} channels={channels} bits={bits} block_align={block_align}"
        ));
    }

    let (data_start, data_end) = data.ok_or("WAV data chunk is missing")?;
    let pcm = &bytes[data_start..data_end];
    if !pcm.len().is_multiple_of(block_align as usize) {
        return Err("WAV data is not aligned to complete frames".into());
    }
    let frames = pcm.len() / block_align as usize;
    let mut channels_summary = Vec::with_capacity(channels as usize);
    for channel in 0..channels as usize {
        let mut peak = 0_u32;
        let mut nonzero = 0;
        let mut sum_squares = 0_f64;
        for frame in 0..frames {
            let offset = frame * block_align as usize + channel * 4;
            let sample = i32::from_le_bytes(pcm[offset..offset + 4].try_into().unwrap());
            let magnitude = sample.unsigned_abs();
            peak = peak.max(magnitude);
            nonzero += usize::from(sample != 0);
            let sample = sample as f64;
            sum_squares += sample * sample;
        }
        let settle_frames = if frames < rate as usize {
            0
        } else {
            rate as usize / 4
        };
        let settled_frames = frames.saturating_sub(settle_frames).max(1);
        let settled_mean = (settle_frames..frames)
            .map(|frame| {
                let offset = frame * block_align as usize + channel * 4;
                i32::from_le_bytes(pcm[offset..offset + 4].try_into().unwrap()) as f64
            })
            .sum::<f64>()
            / settled_frames as f64;
        let settled_square_error = (settle_frames..frames)
            .map(|frame| {
                let offset = frame * block_align as usize + channel * 4;
                let sample =
                    i32::from_le_bytes(pcm[offset..offset + 4].try_into().unwrap()) as f64;
                (sample - settled_mean).powi(2)
            })
            .sum::<f64>();
        channels_summary.push(ChannelSummary {
            peak,
            rms: (sum_squares / frames.max(1) as f64).sqrt(),
            settled_rms: (settled_square_error / settled_frames as f64).sqrt(),
            nonzero,
        });
    }
    Ok(CaptureSummary {
        channels,
        rate,
        bits,
        frames,
        data_bytes: pcm.len(),
        channels_summary,
    })
}

fn validate_channels(summary: &CaptureSummary) -> Result<(), String> {
    if let Some((index, channel)) = summary
        .channels_summary
        .iter()
        .enumerate()
        .find(|(_, channel)| channel.settled_rms < MIN_SETTLED_RMS)
    {
        return Err(format!(
            "capture channel {index} has no acoustic signal after startup: settled_rms={:.1} < {MIN_SETTLED_RMS:.1}",
            channel.settled_rms
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn analyzes_stereo_s32_wav() {
        let mut wav = b"RIFF".to_vec();
        wav.extend_from_slice(&44_u32.to_le_bytes());
        wav.extend_from_slice(b"WAVEfmt ");
        wav.extend_from_slice(&16_u32.to_le_bytes());
        wav.extend_from_slice(&1_u16.to_le_bytes());
        wav.extend_from_slice(&2_u16.to_le_bytes());
        wav.extend_from_slice(&16_000_u32.to_le_bytes());
        wav.extend_from_slice(&128_000_u32.to_le_bytes());
        wav.extend_from_slice(&8_u16.to_le_bytes());
        wav.extend_from_slice(&32_u16.to_le_bytes());
        wav.extend_from_slice(b"data");
        wav.extend_from_slice(&16_u32.to_le_bytes());
        wav.extend_from_slice(&1_i32.to_le_bytes());
        wav.extend_from_slice(&2_i32.to_le_bytes());
        wav.extend_from_slice(&(-3_i32).to_le_bytes());
        wav.extend_from_slice(&(-4_i32).to_le_bytes());
        let summary = analyze_wav(&wav).unwrap();
        assert_eq!(summary.frames, 2);
        assert_eq!(summary.channels_summary[0].peak, 3);
        assert_eq!(summary.channels_summary[1].peak, 4);
        assert!(summary.channels_summary[0].settled_rms > 0.0);
    }

    #[test]
    fn rejects_non_wav_data() {
        assert!(analyze_wav(b"not audio").is_err());
    }

    #[test]
    fn record_header_describes_mono_s16() {
        let header = mono_s16_wav_header(8_000, 16_000);
        assert_eq!(&header[0..4], b"RIFF");
        assert_eq!(u32::from_le_bytes(header[4..8].try_into().unwrap()), 16_036);
        assert_eq!(u16::from_le_bytes(header[22..24].try_into().unwrap()), 1);
        assert_eq!(u32::from_le_bytes(header[24..28].try_into().unwrap()), 8_000);
        assert_eq!(u32::from_le_bytes(header[28..32].try_into().unwrap()), 16_000);
        assert_eq!(u16::from_le_bytes(header[34..36].try_into().unwrap()), 16);
        assert_eq!(u32::from_le_bytes(header[40..44].try_into().unwrap()), 16_000);
    }

    #[test]
    fn downmix_averages_left_and_right_without_overflow() {
        let mut stereo = Vec::new();
        for sample in [i16::MAX, i16::MAX, 100, -300, i16::MIN, i16::MIN] {
            stereo.extend_from_slice(&sample.to_le_bytes());
        }
        stereo.push(0);
        let mut mono = Vec::new();
        downmix_stereo_s16(&stereo, &mut mono);
        let samples: Vec<i16> = mono.chunks_exact(2).map(|pair| i16::from_le_bytes([pair[0], pair[1]])).collect();
        assert_eq!(samples, [i16::MAX, -100, i16::MIN]);
    }

    #[test]
    fn requires_every_microphone_channel_to_carry_acoustic_signal() {
        let summary = CaptureSummary {
            channels: 2,
            rate: 16_000,
            bits: 32,
            frames: 4,
            data_bytes: 32,
            channels_summary: vec![
                ChannelSummary {
                    peak: 3,
                    rms: 2.0,
                    settled_rms: 500_000.0,
                    nonzero: 4,
                },
                ChannelSummary {
                    peak: 1,
                    rms: 1.0,
                    settled_rms: 100_000.0,
                    nonzero: 4,
                },
            ],
        };
        assert_eq!(
            validate_channels(&summary).unwrap_err(),
            "capture channel 1 has no acoustic signal after startup: settled_rms=100000.0 < 250000.0"
        );
    }
}

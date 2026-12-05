use std::fs;
use std::path::PathBuf;
use std::process::Command;

const DEFAULT_DEVICE: &str = "hw:CARD=wm8960soundcard,DEV=0";
const DEFAULT_SECONDS: u64 = 2;
const MAX_SECONDS: u64 = 10;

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
            "--help" => {
                println!(
                    "Usage: hat-audio-capture [--seconds 1..{MAX_SECONDS}] [--device ALSA_DEVICE] [--keep WAV_PATH]"
                );
                return Ok(());
            }
            other => return Err(format!("unknown argument: {other}")),
        }
    }
    if seconds == 0 || seconds > MAX_SECONDS {
        return Err(format!("--seconds must be 1..={MAX_SECONDS}"));
    }
    if device.is_empty() {
        return Err("--device cannot be empty".into());
    }

    let path = keep
        .clone()
        .unwrap_or_else(|| PathBuf::from("/tmp/wainlux-hat-capture.wav"));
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
            "channel={index} peak={} rms={:.1} nonzero={}/{}",
            channel.peak, channel.rms, channel.nonzero, summary.frames
        );
    }
    validate_channels(&summary)?;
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
    nonzero: usize,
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
        channels_summary.push(ChannelSummary {
            peak,
            rms: (sum_squares / frames.max(1) as f64).sqrt(),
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
    if let Some((index, _)) = summary
        .channels_summary
        .iter()
        .enumerate()
        .find(|(_, channel)| channel.nonzero == 0)
    {
        return Err(format!("capture channel {index} contains no nonzero samples"));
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
    }

    #[test]
    fn rejects_non_wav_data() {
        assert!(analyze_wav(b"not audio").is_err());
    }

    #[test]
    fn requires_every_microphone_channel_to_be_live() {
        let summary = CaptureSummary {
            channels: 2,
            rate: 16_000,
            bits: 32,
            frames: 4,
            data_bytes: 32,
            channels_summary: vec![
                ChannelSummary { peak: 3, rms: 2.0, nonzero: 4 },
                ChannelSummary { peak: 0, rms: 0.0, nonzero: 0 },
            ],
        };
        assert_eq!(
            validate_channels(&summary).unwrap_err(),
            "capture channel 1 contains no nonzero samples"
        );
    }
}

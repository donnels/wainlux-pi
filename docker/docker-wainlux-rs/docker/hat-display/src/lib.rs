//! Testable scene and pixel rendering for the LAFVIN 240 x 280 display.

use qrcode::QrCode;

pub mod hardware;

pub fn browser_wav(input: &[u8]) -> Result<Vec<u8>, String> {
    if input.len() < 44 || &input[0..4] != b"RIFF" || &input[8..12] != b"WAVE" {
        return Err("capture is not a RIFF/WAVE file".into());
    }
    let mut format = None;
    let mut data = None;
    let mut cursor = 12;
    while cursor + 8 <= input.len() {
        let size = u32::from_le_bytes(input[cursor + 4..cursor + 8].try_into().unwrap()) as usize;
        let start = cursor + 8;
        let end = match start.checked_add(size) {
            Some(end) if end <= input.len() => end,
            _ => return Err("capture contains a truncated WAV chunk".into()),
        };
        match &input[cursor..cursor + 4] {
            b"fmt " => format = Some(&input[start..end]),
            b"data" => data = Some(&input[start..end]),
            _ => {}
        }
        cursor = end + size % 2;
    }
    let format = format.ok_or("capture has no WAV format chunk")?;
    if format.len() < 16 {
        return Err("capture WAV format is truncated".into());
    }
    let encoding = u16::from_le_bytes(format[0..2].try_into().unwrap());
    let channels = u16::from_le_bytes(format[2..4].try_into().unwrap());
    let rate = u32::from_le_bytes(format[4..8].try_into().unwrap());
    let bits = u16::from_le_bytes(format[14..16].try_into().unwrap());
    let block_align = u16::from_le_bytes(format[12..14].try_into().unwrap());
    if encoding != 1 || channels == 0 || bits != 32 || block_align != channels * 4 {
        return Err("capture must be 32-bit PCM".into());
    }
    let pcm = data.ok_or("capture has no WAV data chunk")?;
    if pcm.len() % block_align as usize != 0 {
        return Err("capture data is not frame-aligned".into());
    }
    let samples = pcm
        .chunks_exact(4)
        .map(|bytes| i32::from_le_bytes(bytes.try_into().unwrap()))
        .collect::<Vec<_>>();
    let frames = samples.len() / channels as usize;
    let mut means = vec![0.0_f64; channels as usize];
    for frame in 0..frames {
        for channel in 0..channels as usize {
            means[channel] += samples[frame * channels as usize + channel] as f64;
        }
    }
    for mean in &mut means {
        *mean /= frames.max(1) as f64;
    }
    let peak = samples
        .iter()
        .enumerate()
        .map(|(index, sample)| (*sample as f64 - means[index % channels as usize]).abs())
        .reduce(f64::max)
        .unwrap_or(0.0);
    if peak == 0.0 {
        return Err("capture contains no acoustic signal".into());
    }
    let raw_gain = 30_000.0 / peak;
    let data_bytes = samples.len() * 2;
    let mut wav = Vec::with_capacity(44 + data_bytes);
    wav.extend_from_slice(b"RIFF");
    wav.extend_from_slice(&(36 + data_bytes as u32).to_le_bytes());
    wav.extend_from_slice(b"WAVEfmt ");
    wav.extend_from_slice(&16_u32.to_le_bytes());
    wav.extend_from_slice(&1_u16.to_le_bytes());
    wav.extend_from_slice(&channels.to_le_bytes());
    wav.extend_from_slice(&rate.to_le_bytes());
    wav.extend_from_slice(&(rate * channels as u32 * 2).to_le_bytes());
    wav.extend_from_slice(&(channels * 2).to_le_bytes());
    wav.extend_from_slice(&16_u16.to_le_bytes());
    wav.extend_from_slice(b"data");
    wav.extend_from_slice(&(data_bytes as u32).to_le_bytes());
    for (index, sample) in samples.into_iter().enumerate() {
        let centered = sample as f64 - means[index % channels as usize];
        let converted = (centered * raw_gain).clamp(i16::MIN as f64, i16::MAX as f64) as i16;
        wav.extend_from_slice(&converted.to_le_bytes());
    }
    Ok(wav)
}

pub const WIDTH: usize = 240;
pub const HEIGHT: usize = 280;
pub const PIXELS: usize = WIDTH * HEIGHT;

const INK: u16 = 0x0000;
const PAPER: u16 = 0xFFFF;
const GREEN: u16 = 0x07E0;
const YELLOW: u16 = 0xFFE0;
const RED: u16 = 0xF800;
const BLUE: u16 = 0x001F;
const GREY: u16 = 0xA514;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    Simulator,
    Real,
}

fn draw_display_test(pixels: &mut [u16; PIXELS], mode: Mode) {
    fill_rect(pixels, 0, 0, WIDTH, 44, BLUE);
    draw_text_centered_in(pixels, 16, 184, 10, "DISPLAY TEST", 2, PAPER);
    draw_text_centered_in(pixels, 184, 232, 13, mode.label(), 1, PAPER);
    fill_rect(pixels, 16, 70, 208, 52, RED);
    fill_rect(pixels, 16, 122, 208, 52, GREEN);
    fill_rect(pixels, 16, 174, 208, 52, BLUE);
    draw_text(pixels, 42, 240, "HAT ONLINE", 3, INK);
}

fn draw_microphone_test(pixels: &mut [u16; PIXELS], mode: Mode, recording: bool) {
    fill_rect(pixels, 0, 0, WIDTH, 44, BLUE);
    draw_text_centered_in(pixels, 16, 184, 10, "MIC TEST", 2, PAPER);
    draw_text_centered_in(pixels, 184, 232, 13, mode.label(), 1, PAPER);
    fill_rect(pixels, 66, 80, 108, 108, YELLOW);
    draw_circle(pixels, 120, 120, 28, INK);
    draw_text(
        pixels,
        if recording { 36 } else { 20 },
        210,
        if recording { "RECORDING" } else { "SPEAK NOW" },
        3,
        RED,
    );
}

fn draw_system_test(pixels: &mut [u16; PIXELS], mode: Mode) {
    fill_rect(pixels, 0, 0, WIDTH, 44, GREY);
    draw_text_centered_in(pixels, 16, 184, 10, "SYSTEM TEST", 2, PAPER);
    draw_text_centered_in(pixels, 184, 232, 13, mode.label(), 1, PAPER);
    draw_wrench(pixels, 72, 70);
    draw_text_centered(pixels, 204, "PI / HAT", 3, INK);
    draw_text_centered(pixels, 242, "LED OFF", 2, GREY);
}

fn draw_wrench(pixels: &mut [u16; PIXELS], x: usize, y: usize) {
    draw_circle(pixels, x + 28, y + 28, 28, GREY);
    draw_circle(pixels, x + 28, y + 28, 14, PAPER);
    fill_rect(pixels, x + 25, y, 24, 24, PAPER);
    draw_line(pixels, x + 43, y + 43, x + 104, y + 104, 20, GREY);
    draw_circle(pixels, x + 104, y + 104, 11, GREY);
    draw_circle(pixels, x + 104, y + 104, 5, PAPER);
}

impl Mode {
    fn label(self) -> &'static str {
        match self {
            Self::Simulator => "SIM",
            Self::Real => "REAL",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum State {
    Offline,
    Ready { mode: Mode },
    ReviewLoaded { mode: Mode },
    BurnPending { mode: Mode },
    SystemTest { mode: Mode },
    AudioTest { mode: Mode },
    DisplayTest { mode: Mode },
    MicrophoneTest { mode: Mode, recording: bool },
    Operating { mode: Mode, percent: Option<u8> },
    Stopped { mode: Mode },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Scene {
    Idle,
    Review,
    AudioTest,
    SystemTest,
    Warning,
    Error,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Rgb {
    pub red: bool,
    pub green: bool,
    pub blue: bool,
}

impl State {
    pub fn led(self) -> Rgb {
        match self {
            Self::Ready { .. } => Rgb { red: false, green: true, blue: false },
            Self::ReviewLoaded { .. } | Self::BurnPending { .. } => Rgb { red: false, green: true, blue: false },
            Self::SystemTest { .. } => Rgb { red: false, green: false, blue: false },
            Self::Operating { .. } | Self::Stopped { .. } | Self::Offline => Rgb { red: true, green: false, blue: false },
            Self::AudioTest { .. } | Self::MicrophoneTest { .. } => Rgb { red: false, green: false, blue: true },
            Self::DisplayTest { .. } => Rgb { red: false, green: true, blue: true },
        }
    }

    pub fn blink_led(self) -> bool {
        matches!(
            self,
            Self::ReviewLoaded { .. }
                | Self::BurnPending { .. }
                | Self::Operating { mode: Mode::Real, .. }
        )
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Frame {
    scene: Scene,
    pixels: Box<[u16; PIXELS]>,
}

impl Frame {
    pub fn render(access_url: &str, state: State) -> Result<Self, String> {
        if access_url.trim().is_empty() {
            return Err("access URL is required".into());
        }

        let scene = match state {
            State::Offline => Scene::Error,
            State::Ready { .. } => Scene::Idle,
            State::ReviewLoaded { .. } | State::BurnPending { .. } | State::Stopped { .. } => Scene::Review,
            State::SystemTest { .. } => Scene::SystemTest,
            State::AudioTest { .. } => Scene::AudioTest,
            State::DisplayTest { .. } => Scene::AudioTest,
            State::MicrophoneTest { .. } => Scene::AudioTest,
            State::Operating { .. } => Scene::Warning,
        };
        let mut pixels = Box::new([PAPER; PIXELS]);

        match state {
            State::Operating { mode, percent } => draw_warning(&mut pixels, mode, percent),
            State::AudioTest { mode } => draw_audio_test(&mut pixels, mode),
            State::SystemTest { mode } => draw_system_test(&mut pixels, mode),
            State::DisplayTest { mode } => draw_display_test(&mut pixels, mode),
            State::MicrophoneTest { mode, recording } => {
                draw_microphone_test(&mut pixels, mode, recording)
            }
            _ => draw_access_screen(&mut pixels, access_url, state)?,
        }

        Ok(Self { scene, pixels })
    }

    pub fn scene(&self) -> Scene {
        self.scene
    }

    pub fn pixels(&self) -> &[u16; PIXELS] {
        &self.pixels
    }

    pub fn bytes(&self) -> Vec<u8> {
        let mut bytes = Vec::with_capacity(PIXELS * 2);
        for pixel in self.pixels.iter() {
            bytes.push((pixel >> 8) as u8);
            bytes.push(*pixel as u8);
        }
        bytes
    }
}

fn draw_access_screen(
    pixels: &mut [u16; PIXELS],
    access_url: &str,
    state: State,
) -> Result<(), String> {
    let (status, status_color, mode) = match state {
        State::Offline => ("OFFLINE", RED, None),
        State::Ready { mode } => ("READY", GREEN, Some(mode)),
        State::ReviewLoaded { mode } => ("DATA LOADED", YELLOW, Some(mode)),
        State::BurnPending { mode } => ("BURN PENDING", YELLOW, Some(mode)),
        State::SystemTest { .. } | State::AudioTest { .. } => unreachable!(),
        State::DisplayTest { .. } => unreachable!(),
        State::MicrophoneTest { .. } => unreachable!(),
        State::Stopped { mode } => ("STOPPED", RED, Some(mode)),
        State::Operating { .. } => unreachable!(),
    };

    fill_rect(pixels, 0, 0, WIDTH, 32, BLUE);
    draw_text_centered(pixels, 8, "K6 STATUS", 2, PAPER);
    let status_width = if status == "DATA LOADED" { 144 } else if status == "BURN PENDING" { 156 } else { 104 };
    fill_rect(pixels, 8, 46, status_width, 28, status_color);
    draw_text_centered_in(pixels, 8, 8 + status_width, 53, status, 2, INK);
    if let Some(mode) = mode {
        draw_mode(pixels, mode);
    }

    draw_qr(pixels, access_url, 35, 82, 170)?;
    draw_text_centered(pixels, 258, "SCAN TO OPEN", 2, INK);
    Ok(())
}

fn draw_warning(pixels: &mut [u16; PIXELS], mode: Mode, percent: Option<u8>) {
    fill_rect(pixels, 0, 0, WIDTH, 44, RED);
    draw_text_centered_in(pixels, 16, 184, 10, "LASER ACTIVE", 2, PAPER);
    draw_text_centered_in(pixels, 184, 232, 13, mode.label(), 1, PAPER);
    draw_laser_symbol(pixels, 58, 64, 124, 112);
    draw_text(pixels, 20, 184, "DO NOT OPEN", 3, RED);
    draw_text(pixels, 38, 214, "KEEP CLEAR", 3, INK);

    fill_rect(pixels, 20, 246, 200, 18, INK);
    let width = percent.unwrap_or(0) as usize * 2;
    fill_rect(pixels, 20, 246, width, 18, GREEN);
    match percent {
        Some(percent) => {
            let label = format!("{percent:>3}%");
            draw_text(pixels, 92, 226, &label, 2, INK);
        }
        None => draw_text(pixels, 66, 226, "WORKING", 2, INK),
    }
}

fn draw_audio_test(pixels: &mut [u16; PIXELS], mode: Mode) {
    fill_rect(pixels, 0, 0, WIDTH, 44, BLUE);
    draw_text_centered_in(pixels, 16, 184, 10, "AUDIO TEST", 2, PAPER);
    draw_text_centered_in(pixels, 184, 232, 13, mode.label(), 1, PAPER);
    draw_speaker(pixels, 62, 78);
    draw_text(pixels, 26, 190, "LISTEN NOW", 3, RED);
    draw_text(pixels, 44, 232, "SHORT TONE", 2, INK);
}

fn draw_speaker(pixels: &mut [u16; PIXELS], x: usize, y: usize) {
    fill_rect(pixels, x + 20, y + 30, 22, 46, INK);
    for row in 0..76 {
        let edge = row.min(76 - row);
        fill_rect(pixels, x + 42, y + row, edge.min(40), 1, INK);
    }
    draw_line(pixels, x + 88, y + 22, x + 112, y + 8, 5, BLUE);
    draw_line(pixels, x + 88, y + 54, x + 112, y + 68, 5, BLUE);
}

fn draw_mode(pixels: &mut [u16; PIXELS], mode: Mode) {
    fill_rect(
        pixels,
        180,
        46,
        52,
        28,
        if mode == Mode::Real { RED } else { BLUE },
    );
    draw_text(pixels, 186, 53, mode.label(), 2, PAPER);
}

fn draw_qr(
    pixels: &mut [u16; PIXELS],
    text: &str,
    x: usize,
    y: usize,
    side: usize,
) -> Result<(), String> {
    let code = QrCode::new(text.as_bytes()).map_err(|error| error.to_string())?;
    let modules = code.width();
    let full = modules + 8;
    let module_size = side / full;
    if module_size < 3 {
        return Err(format!(
            "{full} QR modules need at least {} pixels; got {side}",
            full * 3
        ));
    }

    let actual = full * module_size;
    let offset_x = x + (side - actual) / 2;
    let offset_y = y + (side - actual) / 2;
    fill_rect(pixels, x, y, side, side, PAPER);
    for row in 0..modules {
        for column in 0..modules {
            if code[(column, row)] == qrcode::Color::Dark {
                fill_rect(
                    pixels,
                    offset_x + (column + 4) * module_size,
                    offset_y + (row + 4) * module_size,
                    module_size,
                    module_size,
                    INK,
                );
            }
        }
    }
    Ok(())
}

fn draw_laser_symbol(
    pixels: &mut [u16; PIXELS],
    x: usize,
    y: usize,
    width: usize,
    height: usize,
) {
    let center_x = x + width / 2;
    let center_y = y + height * 67 / 100;
    for row in 0..height {
        let half_width = row * width / (2 * height);
        fill_rect(
            pixels,
            center_x - half_width,
            y + row,
            half_width * 2,
            1,
            YELLOW,
        );
    }
    draw_line(pixels, x, y + height - 1, x + width - 1, y + height - 1, 4, INK);
    draw_line(pixels, x, y + height - 1, center_x, y, 4, INK);
    draw_line(pixels, x + width - 1, y + height - 1, center_x, y, 4, INK);

    for index in 0..12 {
        let angle = index as f32 * std::f32::consts::PI / 6.0;
        draw_ray(pixels, center_x, center_y, angle, 27, 3);
        draw_ray(
            pixels,
            center_x,
            center_y,
            angle + std::f32::consts::PI / 12.0,
            18,
            2,
        );
    }
    draw_circle(pixels, center_x, center_y, 9, INK);
    draw_line(
        pixels,
        center_x,
        center_y,
        center_x + 40,
        center_y,
        3,
        INK,
    );
}

fn draw_ray(
    pixels: &mut [u16; PIXELS],
    x: usize,
    y: usize,
    angle: f32,
    length: usize,
    thickness: usize,
) {
    let end_x = (x as f32 + angle.sin() * length as f32).round() as usize;
    let end_y = (y as f32 - angle.cos() * length as f32).round() as usize;
    draw_line(pixels, x, y, end_x, end_y, thickness, INK);
}

fn draw_circle(
    pixels: &mut [u16; PIXELS],
    center_x: usize,
    center_y: usize,
    radius: usize,
    color: u16,
) {
    let radius_squared = (radius * radius) as isize;
    for dy in -(radius as isize)..=radius as isize {
        for dx in -(radius as isize)..=radius as isize {
            if dx * dx + dy * dy <= radius_squared {
                set_pixel(
                    pixels,
                    (center_x as isize + dx).max(0) as usize,
                    (center_y as isize + dy).max(0) as usize,
                    color,
                );
            }
        }
    }
}

fn draw_line(
    pixels: &mut [u16; PIXELS],
    x0: usize,
    y0: usize,
    x1: usize,
    y1: usize,
    thickness: usize,
    color: u16,
) {
    let mut x0 = x0 as isize;
    let mut y0 = y0 as isize;
    let x1 = x1 as isize;
    let y1 = y1 as isize;
    let dx = (x1 - x0).abs();
    let sx = if x0 < x1 { 1 } else { -1 };
    let dy = -(y1 - y0).abs();
    let sy = if y0 < y1 { 1 } else { -1 };
    let mut error = dx + dy;
    loop {
        let half = thickness.saturating_sub(1) as isize / 2;
        for line_y in y0 - half..=y0 + half {
            for line_x in x0 - half..=x0 + half {
                set_pixel(
                    pixels,
                    line_x.max(0) as usize,
                    line_y.max(0) as usize,
                    color,
                );
            }
        }
        if x0 == x1 && y0 == y1 {
            break;
        }
        let twice_error = error * 2;
        if twice_error >= dy {
            error += dy;
            x0 += sx;
        }
        if twice_error <= dx {
            error += dx;
            y0 += sy;
        }
    }
}

fn set_pixel(pixels: &mut [u16; PIXELS], x: usize, y: usize, color: u16) {
    if x < WIDTH && y < HEIGHT {
        pixels[y * WIDTH + x] = color;
    }
}

fn draw_text(pixels: &mut [u16; PIXELS], x: usize, y: usize, text: &str, scale: usize, color: u16) {
    for (index, character) in text.chars().enumerate() {
        if let Some(glyph) = glyph(character) {
            for row in 0..7 {
                for column in 0..5 {
                    if glyph[row] & (1 << (4 - column)) != 0 {
                        fill_rect(
                            pixels,
                            x + index * 6 * scale + column * scale,
                            y + row * scale,
                            scale,
                            scale,
                            color,
                        );
                    }
                }
            }
        }
    }
}

fn draw_text_centered(
    pixels: &mut [u16; PIXELS],
    y: usize,
    text: &str,
    scale: usize,
    color: u16,
) {
    draw_text_centered_in(pixels, 0, WIDTH, y, text, scale, color);
}

fn draw_text_centered_in(
    pixels: &mut [u16; PIXELS],
    left: usize,
    right: usize,
    y: usize,
    text: &str,
    scale: usize,
    color: u16,
) {
    let width = text
        .chars()
        .count()
        .saturating_mul(6)
        .saturating_mul(scale);
    let available = right.saturating_sub(left);
    let x = left + available.saturating_sub(width) / 2;
    draw_text(pixels, x, y, text, scale, color);
}

fn glyph(character: char) -> Option<[u8; 7]> {
    let character = character.to_ascii_uppercase();
    Some(match character {
        ' ' => [0, 0, 0, 0, 0, 0, 0],
        '!' => [4, 4, 4, 4, 4, 0, 4],
        '%' => [17, 2, 4, 8, 16, 8, 0],
        '-' => [0, 0, 0, 31, 0, 0, 0],
        '/' => [1, 2, 4, 8, 16, 0, 0],
        ':' => [0, 4, 0, 0, 4, 0, 0],
        '0' => [14, 17, 19, 21, 25, 17, 14],
        '1' => [4, 12, 4, 4, 4, 4, 14],
        '2' => [14, 17, 1, 2, 4, 8, 31],
        '3' => [30, 1, 1, 14, 1, 1, 30],
        '4' => [2, 6, 10, 18, 31, 2, 2],
        '5' => [31, 16, 16, 30, 1, 1, 30],
        '6' => [14, 16, 16, 30, 17, 17, 14],
        '7' => [31, 1, 2, 4, 8, 8, 8],
        '8' => [14, 17, 17, 14, 17, 17, 14],
        '9' => [14, 17, 17, 15, 1, 1, 14],
        'A' => [14, 17, 17, 31, 17, 17, 17],
        'C' => [14, 17, 16, 16, 16, 17, 14],
        'D' => [30, 17, 17, 17, 17, 17, 30],
        'E' => [31, 16, 16, 30, 16, 16, 31],
        'G' => [14, 17, 16, 23, 17, 17, 15],
        'I' => [14, 4, 4, 4, 4, 4, 14],
        'K' => [17, 18, 20, 24, 20, 18, 17],
        'L' => [16, 16, 16, 16, 16, 16, 31],
        'N' => [17, 25, 21, 19, 17, 17, 17],
        'O' => [14, 17, 17, 17, 17, 17, 14],
        'P' => [30, 17, 17, 30, 16, 16, 16],
        'R' => [30, 17, 17, 30, 20, 18, 17],
        'S' => [15, 16, 16, 14, 1, 1, 30],
        'T' => [31, 4, 4, 4, 4, 4, 4],
        'U' => [17, 17, 17, 17, 17, 17, 14],
        'V' => [17, 17, 17, 17, 17, 10, 4],
        'W' => [17, 17, 17, 21, 21, 21, 10],
        'Y' => [17, 17, 10, 4, 4, 4, 4],
        'B' => [30, 17, 17, 30, 17, 17, 30],
        'F' => [31, 16, 16, 30, 16, 16, 16],
        'H' => [17, 17, 17, 31, 17, 17, 17],
        'J' => [7, 2, 2, 2, 2, 18, 12],
        'M' => [17, 27, 21, 21, 17, 17, 17],
        'Q' => [14, 17, 17, 17, 21, 18, 13],
        'X' => [17, 17, 10, 4, 10, 17, 17],
        'Z' => [31, 1, 2, 4, 8, 16, 31],
        _ => return None,
    })
}

fn fill_rect(
    pixels: &mut [u16; PIXELS],
    x: usize,
    y: usize,
    width: usize,
    height: usize,
    color: u16,
) {
    let x1 = (x + width).min(WIDTH);
    let y1 = (y + height).min(HEIGHT);
    if x >= x1 || y >= y1 {
        return;
    }
    for row in y..y1 {
        pixels[row * WIDTH + x..row * WIDTH + x1].fill(color);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frame_matches_st7789_dimensions_and_byte_order() {
        let frame = Frame::render(
            "http://piz-k6.local:8081",
            State::Ready {
                mode: Mode::Simulator,
            },
        )
        .unwrap();
        assert_eq!(frame.pixels().len(), 240 * 280);
        let bytes = frame.bytes();
        assert_eq!(bytes.len(), 240 * 280 * 2);
        assert_eq!(bytes[0], (BLUE >> 8) as u8);
        assert_eq!(bytes[1], BLUE as u8);
    }

    #[test]
    fn idle_and_review_screens_include_an_access_qr() {
        for state in [
            State::Ready { mode: Mode::Simulator },
            State::ReviewLoaded { mode: Mode::Real },
            State::BurnPending { mode: Mode::Simulator },
            State::Stopped { mode: Mode::Real },
            State::AudioTest { mode: Mode::Simulator },
        ] {
            let frame = Frame::render("http://piz-k6.local:8081", state).unwrap();
            assert_ne!(frame.scene(), Scene::Warning);
            assert!(frame.pixels()[104 * WIDTH..244 * WIDTH]
                .iter()
                .any(|pixel| *pixel == INK));
        }
    }

    #[test]
    fn operating_screen_replaces_qr_with_warning() {
        let frame = Frame::render(
            "http://piz-k6.local:8081",
            State::Operating {
                mode: Mode::Real,
                percent: Some(75),
            },
        )
        .unwrap();
        assert_eq!(frame.scene(), Scene::Warning);
        assert!(frame.pixels().iter().any(|pixel| *pixel == RED));
        assert!(frame.pixels().iter().any(|pixel| *pixel == YELLOW));
    }

    #[test]
    fn offline_screen_is_explicit_and_requires_access_url() {
        assert_eq!(
            Frame::render("http://piz-k6.local:8081", State::Offline)
                .unwrap()
                .scene(),
            Scene::Error
        );
        assert!(Frame::render(" ", State::Ready { mode: Mode::Simulator }).is_err());
    }

    #[test]
    fn mode_and_pending_burn_are_distinct_states() {
        let simulator = Frame::render(
            "http://piz-k6.local:8081",
            State::BurnPending { mode: Mode::Simulator },
        )
        .unwrap();
        let real = Frame::render(
            "http://piz-k6.local:8081",
            State::BurnPending { mode: Mode::Real },
        )
        .unwrap();
        assert_ne!(simulator.pixels(), real.pixels());
    }

    #[test]
    fn audio_test_has_its_own_non_warning_scene() {
        let frame = Frame::render(
            "http://piz-k6.local:8081",
            State::AudioTest { mode: Mode::Real },
        )
        .unwrap();
        assert_eq!(frame.scene(), Scene::AudioTest);
    }

    #[test]
    fn system_test_has_grey_wrench_scene_and_led_off() {
        let state = State::SystemTest {
            mode: Mode::Simulator,
        };
        let frame = Frame::render("http://piz-k6.local:8081", state).unwrap();
        assert_eq!(frame.scene(), Scene::SystemTest);
        assert_eq!(
            state.led(),
            Rgb {
                red: false,
                green: false,
                blue: false,
            }
        );
    }

    #[test]
    fn microphone_test_distinguishes_lead_from_recording() {
        let lead = Frame::render(
            "http://piz-k6.local:8081",
            State::MicrophoneTest {
                mode: Mode::Simulator,
                recording: false,
            },
        )
        .unwrap();
        let recording = Frame::render(
            "http://piz-k6.local:8081",
            State::MicrophoneTest {
                mode: Mode::Simulator,
                recording: true,
            },
        )
        .unwrap();
        assert_eq!(lead.scene(), Scene::AudioTest);
        assert_ne!(lead.pixels(), recording.pixels());
    }

    #[test]
    fn browser_wav_normalizes_s32_to_audible_s16() {
        let mut input = b"RIFF".to_vec();
        input.extend_from_slice(&44_u32.to_le_bytes());
        input.extend_from_slice(b"WAVEfmt ");
        input.extend_from_slice(&16_u32.to_le_bytes());
        input.extend_from_slice(&1_u16.to_le_bytes());
        input.extend_from_slice(&2_u16.to_le_bytes());
        input.extend_from_slice(&16_000_u32.to_le_bytes());
        input.extend_from_slice(&128_000_u32.to_le_bytes());
        input.extend_from_slice(&8_u16.to_le_bytes());
        input.extend_from_slice(&32_u16.to_le_bytes());
        input.extend_from_slice(b"data");
        input.extend_from_slice(&16_u32.to_le_bytes());
        for sample in [15_000_000_i32, -15_000_000, 30_000_000, -30_000_000] {
            input.extend_from_slice(&sample.to_le_bytes());
        }
        let output = browser_wav(&input).unwrap();
        assert_eq!(u16::from_le_bytes(output[34..36].try_into().unwrap()), 16);
        let peak = output[44..]
            .chunks_exact(2)
            .map(|sample| i16::from_le_bytes(sample.try_into().unwrap()).unsigned_abs())
            .max()
            .unwrap();
        assert_eq!(peak, 30_000);
    }

    #[test]
    fn browser_wav_rejects_dc_only_capture() {
        let mut input = b"RIFF".to_vec();
        input.extend_from_slice(&44_u32.to_le_bytes());
        input.extend_from_slice(b"WAVEfmt ");
        input.extend_from_slice(&16_u32.to_le_bytes());
        input.extend_from_slice(&1_u16.to_le_bytes());
        input.extend_from_slice(&1_u16.to_le_bytes());
        input.extend_from_slice(&16_000_u32.to_le_bytes());
        input.extend_from_slice(&64_000_u32.to_le_bytes());
        input.extend_from_slice(&4_u16.to_le_bytes());
        input.extend_from_slice(&32_u16.to_le_bytes());
        input.extend_from_slice(b"data");
        input.extend_from_slice(&8_u32.to_le_bytes());
        for sample in [12_000_000_i32, 12_000_000] {
            input.extend_from_slice(&sample.to_le_bytes());
        }
        assert_eq!(
            browser_wav(&input).unwrap_err(),
            "capture contains no acoustic signal"
        );
    }

    #[test]
    fn state_selects_unambiguous_status_led_color() {
        assert_eq!(
            State::Ready { mode: Mode::Real }.led(),
            Rgb { red: false, green: true, blue: false }
        );
        assert_eq!(
            State::BurnPending { mode: Mode::Real }.led(),
            Rgb { red: false, green: true, blue: false }
        );
        assert!(State::BurnPending { mode: Mode::Real }.blink_led());
        assert!(!State::Ready { mode: Mode::Real }.blink_led());
        assert!(State::Operating { mode: Mode::Real, percent: None }.blink_led());
        assert!(!State::Operating { mode: Mode::Simulator, percent: None }.blink_led());
        assert_eq!(
            State::Operating { mode: Mode::Real, percent: None }.led(),
            Rgb { red: true, green: false, blue: false }
        );
    }
}

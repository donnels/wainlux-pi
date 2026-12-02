use crate::{Frame, Rgb, HEIGHT, WIDTH};
use rppal::gpio::{Gpio, OutputPin};
use rppal::spi::{Bus, Mode, SlaveSelect, Spi};
use std::thread::sleep;
use std::time::Duration;

const DC_BCM: u8 = 27;
const RESET_BCM: u8 = 4;
const BACKLIGHT_BCM: u8 = 22;
const RED_BCM: u8 = 25;
const GREEN_BCM: u8 = 24;
const BLUE_BCM: u8 = 23;
const ROW_OFFSET: usize = 20;

pub struct St7789 {
    spi: Spi,
    data_command: OutputPin,
    reset: OutputPin,
    backlight: OutputPin,
    red: OutputPin,
    green: OutputPin,
    blue: OutputPin,
}

impl St7789 {
    pub fn open() -> Result<Self, String> {
        let gpio = Gpio::new().map_err(|error| format!("open GPIO: {error}"))?;
        let data_command = gpio
            .get(DC_BCM)
            .map_err(|error| format!("open LCD DC GPIO {DC_BCM}: {error}"))?
            .into_output();
        let reset = gpio
            .get(RESET_BCM)
            .map_err(|error| format!("open LCD reset GPIO {RESET_BCM}: {error}"))?
            .into_output();
        let backlight = gpio
            .get(BACKLIGHT_BCM)
            .map_err(|error| format!("open LCD backlight GPIO {BACKLIGHT_BCM}: {error}"))?
            .into_output_high();
        let red = gpio
            .get(RED_BCM)
            .map_err(|error| format!("open RGB red GPIO {RED_BCM}: {error}"))?
            .into_output_high();
        let green = gpio
            .get(GREEN_BCM)
            .map_err(|error| format!("open RGB green GPIO {GREEN_BCM}: {error}"))?
            .into_output_high();
        let blue = gpio
            .get(BLUE_BCM)
            .map_err(|error| format!("open RGB blue GPIO {BLUE_BCM}: {error}"))?
            .into_output_high();
        let spi = Spi::new(Bus::Spi0, SlaveSelect::Ss0, 32_000_000, Mode::Mode0)
            .map_err(|error| format!("open SPI0 CE0: {error}"))?;
        Ok(Self {
            spi,
            data_command,
            reset,
            backlight,
            red,
            green,
            blue,
        })
    }

    pub fn initialize(&mut self) -> Result<(), String> {
        self.reset.set_high();
        sleep(Duration::from_millis(100));
        self.reset.set_low();
        sleep(Duration::from_millis(100));
        self.reset.set_high();
        sleep(Duration::from_millis(120));

        self.command(0x11, &[])?;
        sleep(Duration::from_millis(120));
        self.command(0x36, &[0x00])?;
        self.command(0x3A, &[0x05])?;
        self.command(0xB2, &[0x0C, 0x0C, 0x00, 0x33, 0x33])?;
        self.command(0xB7, &[0x35])?;
        self.command(0xBB, &[0x32])?;
        self.command(0xC2, &[0x01])?;
        self.command(0xC3, &[0x15])?;
        self.command(0xC4, &[0x20])?;
        self.command(0xC6, &[0x0F])?;
        self.command(0xD0, &[0xA4, 0xA1])?;
        self.command(
            0xE0,
            &[0xD0, 0x08, 0x0E, 0x09, 0x09, 0x05, 0x31, 0x33, 0x48, 0x17, 0x14, 0x15, 0x31, 0x34],
        )?;
        self.command(
            0xE1,
            &[0xD0, 0x08, 0x0E, 0x09, 0x09, 0x15, 0x31, 0x33, 0x48, 0x17, 0x14, 0x15, 0x31, 0x34],
        )?;
        self.command(0x21, &[])?;
        self.command(0x29, &[])?;
        Ok(())
    }

    pub fn set_backlight(&mut self, enabled: bool) -> Result<(), String> {
        self.backlight.clear_pwm().map_err(|error| format!("clear backlight PWM: {error}"))?;
        if enabled {
            self.backlight.set_low();
        } else {
            self.backlight.set_high();
        }
        Ok(())
    }

    pub fn set_led(&mut self, color: Rgb) {
        if color.red { self.red.set_low(); } else { self.red.set_high(); }
        if color.green { self.green.set_low(); } else { self.green.set_high(); }
        if color.blue { self.blue.set_low(); } else { self.blue.set_high(); }
    }

    pub fn fill(&mut self, color: u16) -> Result<(), String> {
        let pixel = [(color >> 8) as u8, color as u8];
        let data = pixel.repeat(WIDTH * HEIGHT);
        self.present_bytes(&data)
    }

    pub fn present(&mut self, frame: &Frame) -> Result<(), String> {
        self.present_bytes(&frame.bytes())
    }

    fn present_bytes(&mut self, data: &[u8]) -> Result<(), String> {
        if data.len() != WIDTH * HEIGHT * 2 {
            return Err(format!(
                "frame is {} bytes, expected {}",
                data.len(),
                WIDTH * HEIGHT * 2
            ));
        }
        self.window(0, 0, WIDTH - 1, HEIGHT - 1)?;
        self.data(data)
    }

    fn window(&mut self, x0: usize, y0: usize, x1: usize, y1: usize) -> Result<(), String> {
        let y0 = y0 + ROW_OFFSET;
        let y1 = y1 + ROW_OFFSET;
        self.command(
            0x2A,
            &[(x0 >> 8) as u8, x0 as u8, (x1 >> 8) as u8, x1 as u8],
        )?;
        self.command(
            0x2B,
            &[(y0 >> 8) as u8, y0 as u8, (y1 >> 8) as u8, y1 as u8],
        )?;
        self.command(0x2C, &[])
    }

    fn command(&mut self, command: u8, data: &[u8]) -> Result<(), String> {
        self.data_command.set_low();
        self.spi
            .write(&[command])
            .map_err(|error| format!("write ST7789 command 0x{command:02X}: {error}"))?;
        if !data.is_empty() {
            self.data(data)?;
        }
        Ok(())
    }

    fn data(&mut self, data: &[u8]) -> Result<(), String> {
        self.data_command.set_high();
        for chunk in data.chunks(4096) {
            self.spi
                .write(chunk)
                .map_err(|error| format!("write ST7789 data: {error}"))?;
        }
        Ok(())
    }
}

impl Drop for St7789 {
    fn drop(&mut self) {
        self.backlight.clear_pwm().ok();
        self.backlight.set_high();
        self.red.set_high();
        self.green.set_high();
        self.blue.set_high();
    }
}

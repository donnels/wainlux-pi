use hat_display::hardware::St7789;
use hat_display::{Frame, State};
use std::thread::sleep;
use std::time::Duration;

fn main() {
    if let Err(error) = run() {
        eprintln!("hat-display-smoke: {error}");
        std::process::exit(1);
    }
}

fn run() -> Result<(), String> {
    let mut args = std::env::args().skip(1);
    let mut url = "http://piz-k6.fritz.box:8081".to_string();
    let mut hold_secs = 5_u64;
    while let Some(argument) = args.next() {
        match argument.as_str() {
            "--url" => url = args.next().ok_or("--url needs a value")?,
            "--hold-secs" => {
                hold_secs = args
                    .next()
                    .ok_or("--hold-secs needs a value")?
                    .parse()
                    .map_err(|_| "--hold-secs must be an integer".to_string())?;
            }
            "--help" => {
                println!("Usage: hat-display-smoke [--url URL] [--hold-secs N]");
                return Ok(());
            }
            _ => return Err(format!("unknown argument: {argument}")),
        }
    }

    let frame = Frame::render(
        &url,
        State::Ready {
            mode: hat_display::Mode::Simulator,
        },
    )?;
    let mut display = St7789::open()?;
    display.initialize()?;
    display.set_backlight(true)?;
    for state in [
        State::Offline,
        State::Ready { mode: hat_display::Mode::Simulator },
        State::AudioTest { mode: hat_display::Mode::Simulator },
    ] {
        display.set_led(state.led());
        sleep(Duration::from_millis(500));
    }
    for _ in 0..2 {
        display.set_led(State::BurnPending { mode: hat_display::Mode::Simulator }.led());
        sleep(Duration::from_secs(1));
        display.set_led(hat_display::Rgb { red: false, green: false, blue: false });
        sleep(Duration::from_secs(1));
    }
    println!("RGB LED test complete: red, green, blue, pending green blink");

    for (name, color) in [("red", 0xF800), ("green", 0x07E0), ("blue", 0x001F)] {
        println!("displaying {name} test frame");
        display.fill(color)?;
        sleep(Duration::from_millis(500));
    }
    println!("displaying Ready screen with access QR; holding for {hold_secs}s");
    display.set_led(State::Ready { mode: hat_display::Mode::Simulator }.led());
    display.present(&frame)?;
    sleep(Duration::from_secs(hold_secs));
    println!("displaying standard laser warning screen; no laser operation is started");
    display.set_led(
        State::Operating {
            mode: hat_display::Mode::Real,
            percent: Some(100),
        }
        .led(),
    );
    display.present(&Frame::render(
        &url,
        State::Operating {
            mode: hat_display::Mode::Real,
            percent: Some(100),
        },
    )?)?;
    sleep(Duration::from_secs(hold_secs));
    println!("turning display backlight off");
    display.set_backlight(false)?;
    sleep(Duration::from_secs(4));
    println!("display test complete; backlight disabled");
    Ok(())
}

//! Watches a monitor or window for some seconds and prints what arrives: pictures, pointer
//! positions and shapes. `watch [seconds] [window id] [--poke]`; `--poke` moves the pointer.

#[cfg(target_os = "linux")]
fn main() -> Result<(), Box<dyn std::error::Error>> {
    use peet_capture::linux::{enumerate_monitors, enumerate_windows, Capturer, Target};
    use std::time::{Duration, Instant};
    let args: Vec<String> = std::env::args().skip(1).collect();
    let poke = args.iter().any(|a| a == "--poke");
    let mut numbers = args.iter().filter(|a| !a.starts_with("--"));
    let seconds: u64 = numbers.next().map_or(Ok(3), |s| s.parse())?;
    let window: Option<u64> = numbers.next().map(|s| s.parse()).transpose()?;
    let desktop = peet_capture::linux::peet_wayland::Desktop::get()?;
    println!(
        "{desktop:?} ready: {:?} locked: {:?}",
        desktop.ready(),
        desktop.locked()
    );
    let monitors = enumerate_monitors()?;
    for m in &monitors {
        println!("{} {:?} {}%", m.name, m.bounds, m.scale_percent);
    }
    for w in enumerate_windows()? {
        println!(
            "{} {:?} {} {:?} minimized={}",
            w.id, w.title, w.process, w.bounds, w.minimized
        );
    }
    let target = window.map_or(Target::Monitor(&monitors[0]), Target::Window);
    let began = Instant::now();
    // `FPS=5` for fewer, and each of them told of.
    let fps: Option<u32> = std::env::var("FPS").ok().map(|f| f.parse()).transpose()?;
    let mut capture = Capturer::new(target, fps.unwrap_or(60))?;
    println!("started in {:?}", began.elapsed());
    let mut input = poke.then(|| desktop.fake_input()).transpose()?;
    let (mut pictures, mut moves, mut step, mut first) = (0, 0, 0, None);
    let mut longest = Duration::ZERO;
    let mut last = Instant::now();
    let began = Instant::now();
    while began.elapsed() < Duration::from_secs(seconds) {
        if let Some(input) = &mut input {
            if began.elapsed() > Duration::from_millis(20) * step {
                step += 1;
                let b = monitors[0].bounds;
                input.move_to(b.x + 100 + step as i32 * 5, b.y + 300)?;
            }
        }
        match capture.acquire(Duration::from_millis(10)) {
            Ok(meta) => {
                if meta.desktop_updated {
                    pictures += 1;
                    first.get_or_insert_with(|| began.elapsed());
                    longest = longest.max(last.elapsed());
                    if fps.is_some() {
                        let f = capture.frame();
                        let middle = f.stride * (f.height as usize / 2) + f.width as usize / 2 * 4;
                        println!(
                            "{:?} middle {:?}",
                            began.elapsed(),
                            &f.bgra[middle..middle + 3]
                        );
                    }
                    last = Instant::now();
                }
                if let Some(c) = meta.cursor {
                    moves += 1;
                    if let Some(s) = &c.shape {
                        let drawn = s.data.iter().filter(|b| **b != 0).count();
                        println!(
                            "shape {}x{} hot {},{} at {},{} visible={} ({drawn} bytes set)",
                            s.width, s.height, s.hotspot_x, s.hotspot_y, c.x, c.y, c.visible
                        );
                    } else if moves % 20 == 1 {
                        println!("pointer {},{} visible={} step {step}", c.x, c.y, c.visible);
                    }
                }
            }
            Err(peet_capture::CaptureError::Timeout) => {}
            Err(err) => {
                println!("ended: {err}");
                break;
            }
        }
    }
    let f = capture.frame();
    if let Ok(path) = std::env::var("PPM") {
        let mut ppm = format!("P6 {} {} 255\n", f.width, f.height).into_bytes();
        ppm.extend(
            f.bgra
                .as_chunks::<4>()
                .0
                .iter()
                .flat_map(|p| [p[2], p[1], p[0]]),
        );
        std::fs::write(path, ppm)?;
    }
    let sum: u64 = f.bgra.iter().step_by(97).map(|b| u64::from(*b)).sum();
    println!(
        "{pictures} pictures (first after {first:?}, longest gap {longest:?}), {moves} pointer \
         updates, last {}x{} checksum {sum}",
        f.width, f.height
    );
    Ok(())
}

#[cfg(not(target_os = "linux"))]
fn main() {}

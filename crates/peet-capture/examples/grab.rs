//! Captures for a few seconds and reports what arrived.
//!
//! `grab [WINDOW TITLE] [FILE.ppm]`: the first window whose title contains the text, or the
//! primary monitor without one (or with `-`). The last frame goes to the file.

#[cfg(target_os = "linux")]
fn main() -> Result<(), Box<dyn std::error::Error>> {
    use peet_capture::linux::{enumerate_monitors, enumerate_windows, Capturer, Target};
    use peet_capture::CaptureError;
    use std::time::{Duration, Instant};

    let args: Vec<String> = std::env::args().skip(1).collect();
    let monitors = enumerate_monitors()?;
    let target = match args.first().filter(|title| *title != "-") {
        None => Target::Monitor(&monitors[0]),
        Some(title) => {
            let windows = enumerate_windows()?;
            let window = windows
                .iter()
                .find(|w| w.title.contains(title))
                .ok_or("no such window")?;
            println!("{window:?}");
            Target::Window(window.id)
        }
    };
    let start = Instant::now();
    let mut capture = Capturer::new(target, 60)?;
    let (mut frames, mut cursors, mut first) = (0, 0, None);
    while start.elapsed() < Duration::from_secs(4) {
        match capture.acquire(Duration::from_millis(100)) {
            Ok(meta) => {
                frames += u32::from(meta.desktop_updated);
                cursors += u32::from(meta.cursor.is_some());
                if meta.desktop_updated && first.is_none() {
                    first = Some(start.elapsed());
                }
            }
            Err(CaptureError::Timeout) => {}
            Err(err) => return Err(err.into()),
        }
    }
    let f = capture.frame();
    println!(
        "{frames} frames ({}x{}, stride {}), {cursors} cursor updates, first after {first:?}",
        f.width, f.height, f.stride
    );
    if let Some(path) = args.get(1).filter(|_| f.width > 0) {
        let mut ppm = format!("P6\n{} {}\n255\n", f.width, f.height).into_bytes();
        for row in f.bgra.chunks_exact(f.stride) {
            for px in row[..f.width as usize * 4].as_chunks::<4>().0 {
                ppm.extend([px[2], px[1], px[0]]);
            }
        }
        std::fs::write(path, ppm)?;
    }
    Ok(())
}

#[cfg(not(target_os = "linux"))]
fn main() {}

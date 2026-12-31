//! What the host needs from a Linux desktop, under the same names as the Windows modules.

pub mod clipboard;
pub mod desktop;
pub mod display;
pub mod service;
pub mod window;

/// Ends the process once the host has shut down, skipping the exit handlers of the libraries it
/// loaded: NVIDIA's never returns while a video encoder is open, and a stream may still be
/// closing its own.
pub fn end(result: anyhow::Result<()>) -> ! {
    extern "C" {
        fn _exit(code: std::ffi::c_int) -> !;
    }
    let code = match result {
        Ok(()) => 0,
        Err(err) => {
            eprintln!("Error: {err:?}");
            1
        }
    };
    peet_input::wait_until_released(std::time::Duration::from_millis(500));
    let _ = std::io::Write::flush(&mut std::io::stdout());
    // SAFETY: no preconditions.
    unsafe { _exit(code) }
}

/// Runs `work` on a thread of its own and waits for it. The blocking D-Bus calls here must not
/// run on an async runtime's threads, and are made from code that does.
fn off_runtime<T: Send>(work: impl FnOnce() -> T + Send) -> Option<T> {
    std::thread::scope(|scope| scope.spawn(work).join().ok())
}

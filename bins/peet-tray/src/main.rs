//! `peet-tray`: the PeetConnect notification-area app.
//!
//! Shows whether this machine's host is running, who is connected, and lets the person at the
//! keyboard disconnect viewers, pause new connections, start or stop a console host, and start
//! everything at sign-in. It talks to the host over the local control pipe (`peet-control`),
//! so it works the same whether the host is a console process or runs as a service.
//!
//! Launching the tray starts a console host when none is running after a short grace period,
//! unless the PeetConnect service is there to be the host; `--no-host` only
//! watches.

#![cfg_attr(windows, windows_subsystem = "windows")]

#[cfg(windows)]
mod access;
#[cfg(windows)]
mod app;
#[cfg(windows)]
mod clipboard;
#[cfg(any(windows, target_os = "linux"))]
mod host;
#[cfg(any(windows, target_os = "linux"))]
mod link;
#[cfg(target_os = "linux")]
mod linux;
#[cfg(any(windows, target_os = "linux"))]
mod text;
#[cfg(any(windows, target_os = "linux"))]
mod update;

#[cfg(any(windows, target_os = "linux"))]
fn main() -> anyhow::Result<()> {
    if std::env::args().skip(1).any(|a| a == "--version") {
        // Without a console on Windows, but an update on Linux asks before it installs this.
        println!("peet-tray {}", peet_update::VERSION);
        return Ok(());
    }
    let start_host = !std::env::args().skip(1).any(|a| a == "--no-host");
    #[cfg(windows)]
    return app::run(start_host);
    #[cfg(target_os = "linux")]
    return linux::run(start_host);
}

#[cfg(not(any(windows, target_os = "linux")))]
fn main() -> anyhow::Result<()> {
    anyhow::bail!("peet-tray supports Windows and Linux only")
}

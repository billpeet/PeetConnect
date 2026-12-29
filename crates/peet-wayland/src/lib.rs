//! The host's connection to the Wayland compositor.
//!
//! Wayland has no equivalent of "any program may read the screen and inject input"; each
//! compositor decides. This crate speaks KWin's own protocols, the ones Plasma's RDP server
//! uses, because they need nobody at the screen to approve a prompt:
//!
//! - `zkde_screencast_unstable_v1`: PipeWire streams of outputs and single windows,
//! - `org_kde_kwin_fake_input`: pointer, wheel, keys and (from version 6) text,
//! - `org_kde_plasma_window_management`: the window list, focus and state,
//! - `ext_data_control_manager_v1`: the clipboard, without needing focus,
//! - `org_kde_kwin_dpms_manager`: waking sleeping displays.
//!
//! Earlier Plasma 6 releases hand these only to executables whose installed `.desktop` file asks
//! for them (`X-KDE-Wayland-Interfaces`, matched on the absolute path in `Exec`); KWin 6.8.4 no
//! longer checks. `cargo xtask install-linux` and the Arch package install that file; see
//! `packaging/linux`.
//!
//! [`Desktop::get`] returns the process's one connection. A thread reads its events and keeps
//! the state current; calls are cheap and may come from any thread.

#[cfg(target_os = "linux")]
mod clipboard;
#[cfg(target_os = "linux")]
mod desktop;
pub mod layout;

#[cfg(target_os = "linux")]
pub use desktop::{Desktop, Error, FakeInput, Screencast, Window};
pub use layout::Output;

//! The host's connection to the Wayland compositor.
//!
//! Wayland has no equivalent of "any program may read the screen and inject input"; each
//! compositor decides. This crate speaks what KWin and Hyprland offer, because it needs nobody at
//! the screen to approve a prompt.
//!
//! On KWin those are its own protocols, the ones Plasma's RDP server uses:
//!
//! - `zkde_screencast_unstable_v1`: PipeWire streams of outputs and single windows,
//! - `org_kde_kwin_fake_input`: pointer, wheel, keys and (from version 6) text,
//! - `org_kde_plasma_window_management`: the window list, focus and state,
//! - `org_kde_kwin_dpms_manager`: waking sleeping displays.
//!
//! On Hyprland (0.54 and later):
//!
//! - `ext_image_copy_capture_v1`: pictures of outputs and single windows ([`ScreenCopy`]),
//! - `zwlr_virtual_pointer_v1` and `zwp_virtual_keyboard_v1`: pointer, wheel, keys and text,
//! - Hyprland's socket: the window list, focus, sizes, the lock screen,
//! - `zwlr_output_power_management_v1`: waking sleeping displays.
//!
//! Both have `ext_data_control_manager_v1`: the clipboard, without needing focus.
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
mod copy;
#[cfg(target_os = "linux")]
mod desktop;
#[cfg(target_os = "linux")]
mod hyprland;
pub mod layout;
#[cfg(target_os = "linux")]
mod virtual_input;

#[cfg(target_os = "linux")]
pub use copy::{Layout, Picture, ScreenCopy, Source};
#[cfg(target_os = "linux")]
pub use desktop::{Desktop, Error, FakeInput, Screencast, Window};
pub use layout::Output;

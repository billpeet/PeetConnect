<img src="assets/icon.svg" width="64" height="64" alt="">

# PeetConnect

[![CI](https://github.com/billpeet/peetconnect/actions/workflows/ci.yml/badge.svg)](https://github.com/billpeet/peetconnect/actions/workflows/ci.yml)
[![License: MIT](https://img.shields.io/badge/license-MIT-blue.svg)](LICENSE)

Fast, lightweight remote desktop built for Tailscale. Rust end to end, MIT licensed.

- **Tailscale-native.** Hosts are reached by MagicDNS name or 100.x address and authorise viewers
  by their tailnet identity (`whois`), so there is no account, relay or port forwarding.
- **Off the tailnet too.** A broker you host yourself gives each computer a nine-digit ID. Viewers
  connect by ID from anywhere, directly through NAT when they can and through the broker's relay
  when they cannot, still encrypted end to end. A new device pairs over Tailscale once, with the
  host's password, or by someone at the host clicking Accept.
- **Low latency.** Hardware H.264 both ways over QUIC, with the video drawn by the compositor
  rather than the UI: DXGI capture, Media Foundation and DirectComposition on Windows; KWin or
  Hyprland capture, NVENC or VA-API and a Wayland subsurface on Linux. Several monitors at once,
  laid out as on the host.
- **Agent-friendly.** A headless CLI and an MCP server let an LLM agent see and drive a machine
  without a window.
- **Unattended.** Runs as a console app, as a Windows service that follows the active session, or
  as a systemd user service on Linux.

Status: early development. Host, viewer and tray for Windows and for Linux with KDE Plasma or
Hyprland on Wayland (see [Linux](#linux)). Clean-room, no AnyDesk or RustDesk code.
See [docs/PLAN.md](docs/PLAN.md) for architecture, decisions and milestones.

## Install and update

From the [releases](https://github.com/billpeet/PeetConnect/releases):

- **Windows:** run `PeetConnect-<version>-setup.exe`. It installs for you alone, or for everyone
  on the computer when run as administrator. The installer is not signed yet, so SmartScreen
  warns about it.
- **Linux:** unpack `PeetConnect-<version>-linux-x64.tar.gz` and run `./install.sh`. It installs into
  `~/.local`, without root. See [Linux](#linux) for what it needs.

Both update themselves once no viewer is connected, and put the version before back if the new
host does not start. The tray's menu and the viewer's updates button show what is going on, and
let you install at once or switch automatic installs off. So does the command line:

```
peet update                       # check and install now
peet update --channel canary      # every change on master as soon as it is built
peet update --channel stable      # finished releases (the default)
peet update --automatic off       # ask before installing
```

Host and viewer need the same protocol version, so when a canary changes it, computers on Stable
cannot connect to ones on Canary until the next release. How it works:
[docs/PACKAGING.md](docs/PACKAGING.md#updates).

## Layout

| Path | What |
|---|---|
| `crates/peet-proto` | Wire protocol types and framing. No platform code. |
| `crates/peet-tailscale` | Client for the local tailscaled API: peer discovery and `whois` identity. |
| `crates/peet-capture` | Screen capture: DXGI Desktop Duplication with GDI fallback (Windows), KWin screencasts through PipeWire or Hyprland's image copy (Linux). |
| `crates/peet-transport` | QUIC over two stacks: quinn on the tailnet, iroh off it (NAT traversal and relay). Device keys, TLS from them, the broker directory client, the SPAKE2 password exchange, tagged framed streams. |
| `crates/peet-core` | Client core: choosing a path (Tailscale or broker), connect, handshake and pairing, control, video events, screenshots; `client.toml` and the known hosts. Shared by viewer, CLI and MCP. |
| `crates/peet-broker-api` | The broker's directory API: wire types, nine-digit host IDs, request signing. |
| `crates/peet-update` | Updates: channels, the signed manifest, downloads, installing, and going back when a version does not work. |
| `crates/peet-codec` | H.264 encode (Media Foundation hardware/software; openh264 behind an off-by-default feature for benchmarks) and decode (Media Foundation + DXVA), GPU colour conversion. On Linux both through FFmpeg: NVENC, VA-API or x264, and CUDA, VA-API or the CPU. |
| `crates/peet-control` | Local control API of a running host: JSON lines over the `\\.\pipe\peetconnect-host` named pipe, or `$XDG_RUNTIME_DIR/peetconnect/host.sock` on Linux (status, sessions, notices; disconnect, pause, shutdown). |
| `crates/peet-input` | Synthesises mouse and keyboard input with `SendInput`, or KWin's fake input or Hyprland's virtual devices on Linux; layout-independent key table. |
| `crates/peet-wayland` | The Linux host's connection to KWin or Hyprland: outputs, windows, screen capture, input, clipboard. |
| `bins/peet` | Command line, and the `mcp` subcommand: an MCP server exposing hosts as agent tools. |
| `bins/peet-bench` | Capture and encode benchmarks. |
| `bins/peet-broker` | The broker: iroh relay plus directory, one Linux process in a Docker image. See [its README](bins/peet-broker/README.md). |
| `bins/peet-host` | Host: serves monitors to authorised tailnet viewers; injects input; runs as a console process, a LocalSystem service or a systemd user service. |
| `bins/peet-tray` | Notification-area (system tray) app for the host: status icon, connected viewers, connect/disconnect notifications, disconnect, pause, start/stop host, start with Windows. |
| `bins/peet-viewer` | GPUI viewer: home screen with tailnet devices, favourites and recents; `--connect <host>` for a direct session; `--loopback` test rig. |
| `crates/peet-winres` | Build-script helper: embeds the app icon and version info in the Windows executables. |
| `xtask` | Repository chores; `cargo xtask icons` regenerates `assets/peetconnect.ico` and `assets/icon-256.png` from the SVGs; `cargo xtask dist` packages a release; `cargo xtask install-linux` installs a build on a Linux desktop. |

## Try it

Requires a Rust toolchain and a running Tailscale client.

```
cargo run -p peet -- peers          # online tailnet devices
cargo run -p peet -- peers --all    # include offline
cargo run -p peet -- whoami
cargo run -p peet -- whois 100.x.y.z
cargo run -p peet -- --json peers   # machine-readable

cargo run --release -p peet-bench -- monitors
cargo run --release -p peet-bench -- encoders
cargo run --release -p peet-bench -- capture --seconds 5   # writes bench-out/monitor-<id>.h264
```

The benchmark opens animated windows on each monitor so the capturer always has motion.

```
cargo run --release -p peet-viewer -- --loopback --present d3d    # loopback mirror of the primary monitor
cargo run --release -p peet-viewer -- --loopback --present d3d --upscale 3840x2160 --bitrate-kbps 30000
cargo run --release -p peet-viewer -- --loopback --present gpui   # the rejected image-element path, for comparison
```

Stage timings print to stderr every two seconds.

### Remote session over Tailscale

On the machine to be viewed:

```
cargo run --release -p peet-host -- --allow-user you@example.com
```

Authorisation is the tailnet identity reported by tailscaled's `whois` for the connecting
address, matched against `--allow-user`, `--allow-tag`, `--allow-node` or `--allow-any-tailnet`
(plus an optional `--pin`). `--allow-device <key>` admits one device by the key `peet id`
prints, which every viewer proves in the TLS handshake. Anything else from a non-tailnet address
is rejected. A config
file (`%APPDATA%\PeetConnect\host.toml`, see `bins/peet-host/src/config.rs`) holds the same
settings. Allow `peet-host.exe` through Windows Firewall when prompted.

On the viewing machine:

```
cargo run --release -p peet-viewer                                  # home screen
cargo run --release -p peet-viewer -- --connect <magicdns-name-or-100.x.y.z>
cargo run --release -p peet -- monitors <host>                      # headless: list monitors
cargo run --release -p peet -- screenshot <host> -o shot.png        # headless: PNG still
```

The home screen lists the devices on your tailnet (live, with online state), your favourites
(star a row) and recent connections; click a row or type an address and press Enter. A PIN box
sits next to the address (Tab switches between them); a host that wants a PIN sends you back to
it with a plain message. Frame-rate and bitrate presets below the address apply to the next
session. Those and the lists persist in `%APPDATA%\PeetConnect\viewer.toml`.

In a session the viewer forwards mouse and keyboard to the host. The bar at the top shows the
host, the stream statistics and buttons for each monitor, all monitors, fullscreen and
disconnect; the same from the keyboard is `Ctrl+Alt+1`..`9`, `Ctrl+Alt+0`, `Ctrl+Alt+F` and
`Ctrl+Alt+D`. In fullscreen the bar hides and comes back when the pointer touches the top edge.
Every other key reaches the remote machine. The host injects input with `SendInput` and so drives
whatever has focus in the interactive session. The clipboard syncs both ways (text only): copy on
either side and paste on the other. While connecting, and after a drop, a card over the video says
what is happening and offers to cancel; the viewer reconnects on its own with backoff and returns
to the monitor you were watching. A host that never answered or rejected you is reported back on
the home screen in plain words.

### Off the tailnet: the broker

A broker lets a viewer reach a host that is not on its tailnet, by the host's nine-digit ID.
You run it yourself ([bins/peet-broker](bins/peet-broker/README.md); a small Docker container
behind any HTTPS reverse proxy) and hand out enrolment tokens. Each device registers with a token
once; after that it is known by its key.

The installer asks for the broker URL and a token (both optional). By hand:

```
peet-host --set-broker https://broker.example.net --broker-token pbt_...   # the host (add --for-service for the service)
peet-host --set-password                                                    # optional: let devices pair with a password
peet broker --url https://broker.example.net --token pbt_...                # the viewer, CLI and MCP server
```

The host registers when it starts, keeps its router port mapped with UPnP when the router allows
it, and shows its ID in the tray (with a Copy item) along with its key's fingerprint. In the
viewer, type the ID into the address box. Tailscale stays the first choice: a computer you have
reached over Tailscale is tried that way first (3 s), and through the broker otherwise. The
session bar says which path is in use ("Tailscale", "Broker · direct", "Broker · relayed").

A device the host does not know yet has three ways in, and each ends with it on the host's paired
list (tray: Paired devices, where it can be removed):

- **Tailscale.** Connect once over the tailnet; the host pairs the device as it connects.
- **Password.** The viewer shows a password box. The password never crosses the network (SPAKE2,
  bound to the connection), and five wrong tries lock that device out for 10 minutes.
- **Accept.** "Ask to be let in" puts a dialog on the host's screen (Accept, Always allow, Deny;
  60 s). Only while the tray is running and the screen is unlocked.

The viewer remembers each host's key (`%LOCALAPPDATA%\PeetConnect\known_hosts.toml`) and refuses
a host that presents a different one through the broker. The first connection to a computer by ID
shows its key's fingerprint, to compare with the host's tray. The CLI takes IDs everywhere, plus
`--via tailscale|broker` to force a path; `peet hosts` lists known computers and whether the
broker says they are online.

The CLI drives input headlessly, which is how an agent clicks and types without a window:

```
cargo run --release -p peet -- move  <host> 400 300          # pointer to monitor-relative x y
cargo run --release -p peet -- click <host> 400 300          # move then left-click
cargo run --release -p peet -- type  <host> "hello world"    # Unicode text
cargo run --release -p peet -- key   <host> ctrl+alt+delete  # a key chord
cargo run --release -p peet -- scroll <host> --dy 3          # wheel notches
cargo run --release -p peet -- clipboard <host>              # read the host clipboard
cargo run --release -p peet -- clipboard <host> --set "hi"   # write the host clipboard
```

Coordinates are relative to the chosen monitor (`--monitor`, default primary) unless
`--absolute` is given.

### Agent surface (MCP)

`peet mcp` runs a [Model Context Protocol](https://modelcontextprotocol.io) server on stdio, so
an LLM agent can drive hosts as tools with no GUI. It keeps one QUIC session per host open across
tool calls and reconnects lazily, so a run of clicks and screenshots reuses a single connection.

```
cargo run --release -p peet -- mcp
```

Register it with an MCP client by pointing the client at the `peet` binary with the `mcp`
argument. The tools are `peet_peers`, `peet_monitors`, `peet_windows`, `peet_focus_window`,
`peet_resize_window`, `peet_screenshot` (returns a PNG image), `peet_move`, `peet_click`,
`peet_scroll`, `peet_type`, `peet_key`, `peet_clipboard_get` and `peet_clipboard_set`. Each takes
the target `host` (a tailnet name or address, a broker ID or a device key) and an optional `pin`;
coordinates are monitor-relative unless `absolute` is set. A device the host does not know yet
has to pair first (with the viewer, or `peet --password`). For a newline, send `peet_key` with `enter` rather
than a `\n` in `peet_type`.

### Tray app

`peet-tray` sits in the notification area of the host machine. Launched, it starts a console host
(windowless, logging to `%LOCALAPPDATA%\PeetConnect\host.log`) unless one is already running or
the PeetConnect service is (its worker is the host then); `--no-host` only watches. A console host
runs as you, without elevation, so Windows stops its input from reaching programs running as
administrator; use the service for those. The icon shows the state: red when accepting, a green
dot while someone is viewing, an amber pause badge while paused, grey when no host is running.
Its menu lists connected viewers (click one to disconnect it; the viewer is told and does not
reconnect), and has Pause new connections, Start/Stop/Restart host, Open configuration (creates a
commented `host.toml` if there is none), Open host log, Start with Windows (a per-user Run key)
and Quit, which also stops a host the tray started. Windows notifications announce viewers connecting,
leaving, and connections refused.

The tray reads allow rules from `%APPDATA%\PeetConnect\host.toml`, not from flags, so set at
least one `[allow]` rule there. It also works with the service: the service's worker serves the
same control pipe, and the tray shows "(service)" and offers no Stop.

### Unattended access (Windows service)

For a machine you want to reach when nobody is signed in, install the host as a service. It runs
as LocalSystem and launches a worker, also as LocalSystem, into the active console session, which
is what lets it capture and inject across sign-in, the lock screen, UAC prompts and programs
running as administrator.

```
scripts\install-service.ps1 -AllowUser you@example.com      # installs and starts (prompts for admin)
scripts\install-service.ps1 -Uninstall                      # stops and removes
```

The service reads `%ProgramData%\PeetConnect\host.toml` (Administrators only) and logs to
`%ProgramData%\PeetConnect\logs`. Installing writes the allow rules you pass into that file if it
does not exist yet; afterwards edit it (tray: Open configuration, which asks for admin) and restart
the service (tray: Restart service). Under the hood the script runs `peet-host --install <flags>`
elevated and `sc start PeetConnect`.

The service path is implemented but unverified: the development machine has no administrator
rights to install a service, and the secure-desktop and session-switch behaviour needs a locked
machine to exercise. The interactive host (`--console`, the default) is the tested mode.

### Linux

The host, viewer and tray run on KDE Plasma 6 under Wayland, and on Hyprland 0.57 or later. The host
uses what these compositors offer programs directly, because that lets it share the screen with
nobody there to click a consent prompt; on another desktop it says so and stops. The viewer needs any
Wayland compositor with `wp_viewporter`, though it has only been tried on these two. The command line
(`peet`) runs anywhere.

The download from the releases needs glibc 2.36 or later (Debian 12, Ubuntu 24.04, Fedora 37) and
the libraries a desktop has. It brings its own FFmpeg, which has no software encoder: to share the
computer it needs a graphics card that encodes H.264, NVIDIA with driver 530 or later, or AMD or
Intel with VA-API. Without one, build from source, which uses your distribution's FFmpeg and x264.
The viewer needs no such card. `peet setup --remove` removes it.

From source, also for yourself and into `~/.local`, but without updates:

```
cargo xtask install-linux      # builds, then installs programs, menu entries and icons
cargo xtask uninstall-linux    # removes them; settings and pairings stay
```

or build an Arch package with `makepkg -si` in `packaging/linux`. Building needs PipeWire, FFmpeg
(6.0 or later), Wayland, EGL and xkbcommon with their development files; the list for Debian and
Ubuntu is in `.github/workflows/ci.yml`.

Install the host rather than running it from `target/`: earlier Plasma 6 releases give screen
capture and input only to a program whose installed `.desktop` file asks for them, matched by path.
Plasma 6.8.4, which this was developed on, does not check.

To share the computer, install the host as a service of your own:

```
peet-host --install --allow-user you@example.com    # runs now and whenever you sign in
peet-host --uninstall
```

It keeps serving while the screen is locked, so you can unlock it from the viewer. It cannot show
the sign-in screen: after a restart someone has to sign in first (or turn on automatic sign-in).
The settings are in `~/.config/PeetConnect/host.toml` and the log is
`journalctl --user -u peetconnect-host`.

On Hyprland:

- The service starts with `graphical-session.target`, which Hyprland starts by itself.
- If you turned on `ecosystem:enforce_permissions`, allow the host `screencopy`, or viewers see
  "permission denied" instead of the screen. Rules for `keyboard` go by the name of the device: if
  yours deny unknown ones, allow `hl-virtual-keyboard.*`, or typing does nothing.
- If the host is killed while a viewer holds a key down, Hyprland keeps it down. Setting
  `input:virtualkeyboard:release_pressed_on_close` prevents that.
- While the screen is locked, viewers see the lock screen but no single windows.
- Text typed with `peet type` or by an agent goes through a keyboard whose layout has the characters
  beyond ASCII that it needs, and Hyprland tells every program the layout in use. Do not type
  a password with such characters that way.
- Displays stay on during a session if hypridle runs them (its `ignore_dbus_inhibit` must be off).
- Viewers see the pointer as part of the video, a little later than elsewhere, because Hyprland does
  not hand out its image.
- Resizing a tiled window from the viewer changes the split it is in, and does nothing to a window
  that has the workspace to itself.
- The tray icon and the notifications need a bar and a notification daemon that show them.

The tray has the same menu as on Windows, and a left click opens the viewer. A device asking to be
let in appears as a notification with Accept, Always allow and Deny, and in the tray's menu. If the
service is not installed, the tray starts the host itself.

Differences from Windows: no `--loopback`, and wherever this page says `%APPDATA%\PeetConnect` and `%LOCALAPPDATA%\PeetConnect`,
read `~/.config/PeetConnect` and `~/.local/share/PeetConnect`.

## Development

```
cargo fmt --all --check
cargo clippy --workspace --all-targets
cargo test --workspace
```

CI runs the same on Windows and Ubuntu with warnings denied. `Cargo.lock` pins `libc` to 0.2.189:
GPUI's Linux build pulls `xattr 0.2`, which does not compile against newer `libc`; keep the pin
when running `cargo update` until GPUI drops that dependency.

The app icon lives in `assets/icon.svg` (with a flat `assets/icon-small.svg` for the 32 px and smaller frames). After editing either, run `cargo xtask icons` and commit the regenerated `.ico` and `.png`; the build embeds the committed `.ico`.

## Licence

MIT. See [LICENSE](LICENSE).

The viewer's interface icons are from [Lucide](https://lucide.dev) (ISC); see `bins/peet-viewer/assets/icons/LICENSE.txt`.

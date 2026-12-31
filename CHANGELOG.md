# Changelog

User-visible changes per release. Add notes under "Unreleased" as you go;
`cargo xtask release <version>` moves them under the new version.

## Unreleased

### Added

- Two update channels. Stable has the finished releases; Canary has every change as soon as it is
  built. Choose in the tray's menu, in the viewer, or with `peet update --channel`.
- The viewer shows updates: what the updater is doing, a button to install and restart, the
  channel, and what is new since the version you used before.
- If an update leaves the host unable to start, the version before it comes back by itself, and
  that update is not tried again unless you ask for it.
- A download for Linux that installs into `~/.local` without root, brings its own FFmpeg and updates
  itself. Sharing a computer with it needs a graphics card that encodes H.264.
- Updates are not downloaded over a metered connection unless you ask, and a download is kept when
  the computer restarts.
- `peet update --automatic on|off`.
- Linux, on KDE Plasma 6 under Wayland: the host, the viewer and the tray. `cargo xtask
  install-linux` installs them for the current user, and `packaging/linux` has an Arch package.
  - The host captures through KWin and PipeWire and encodes with NVENC, VA-API or x264. It streams
    monitors and single windows, takes mouse, keyboard and text input, syncs the clipboard, and
    keeps working while the screen is locked. `peet-host --install` runs it as a systemd user
    service from sign-in on.
  - The viewer decodes with CUDA, VA-API or the CPU.
  - The tray has the Windows menu; left click opens the viewer. Requests to be let in are
    notifications with Accept, Always allow and Deny.
- Hyprland, 0.57 or later, as well as Plasma: the host shares monitors and single windows, takes
  mouse, keyboard and text input, follows its lock screen and wakes its displays. The pointer is part
  of the video there, because Hyprland does not hand out its image.

### Fixed

- The Windows host could crash when a window was captured (a screenshot or a single-window stream)
  more than about ten seconds after the previous capture.
- Input from different connections no longer mixes: `peet key` right after `peet type` waits until
  the text has been typed.
- Disconnecting a session at the host also stops the text it was still typing.
- A click lands where it was sent, even if somebody moves the mouse while it waits for typing to
  finish.
- Streams captured with Windows.Graphics.Capture, such as single windows, drop fewer pictures
  at 60 fps.
- A `peet` command ends its session as it exits. The host often kept it open for another eight
  seconds.
- The viewer follows the host's displays during a session. It used to stretch the picture after a
  resolution change, and stayed on a display that had been unplugged. Now it moves to the primary
  display, and displays that appear join the list. This needs the new version on the host.
- The viewer keeps its frame rate and bitrate limits when you switch displays or open a window, and
  finds the display you were watching again after a reconnect, even if the host renumbered them.
- The viewer's window no longer shows the windows behind it: on Windows while connecting, and when
  the window grew while the host's screen was still; on Linux while a cancelled reconnect ended.
- If the viewer's decoder fails, the session ends and says why, even if the host's screen is still.
- On Windows, the viewer no longer shows a line of padding, often green, at the bottom of the video
  when the picture's height is not a multiple of 16, as with 1080p. It also squashed the picture.
- Resizing the viewer while it shows a single window no longer makes it jump back to its old size
  before the host's window follows, or stay there.
- Cancelling a connection attempt, or a reconnect, returns to the home screen promptly. It used to
  wait for the attempt to time out, and could then report that as an error.

## 0.5.0 - 2026-11-29

Host and viewer must both be 0.5: the connection protocol changed (version 3), and older viewers
and hosts are told the versions do not match.

### Added

- Reach computers that are not on your tailnet. A broker you run yourself (`peet-broker`, a
  Docker image) gives each host a nine-digit ID; type it into the viewer's address box.
  Connections go directly through NAT when they can (with the router's port mapped by UPnP when
  it allows) and through the broker's relay when they cannot, encrypted end to end between the
  two computers either way. Tailscale stays the first choice whenever the host is on the tailnet.
- The installer asks for the broker URL and an enrolment token (optional, both install modes).
  `peet-host --set-broker` and `peet broker` set them later.
- Three ways for a new device to get in off the tailnet, each ending with it on the host's
  paired list:
  - connect once over Tailscale;
  - the host's password (`peet-host --set-password`), checked without it crossing the network,
    with a lockout after five wrong tries;
  - "Ask to be let in": a dialog on the host's screen with Accept, Always allow and Deny.
- The tray shows the host's ID (with Copy), its key's fingerprint, the broker connection, and
  the paired devices, each with Remove.
- The viewer remembers each computer's key and refuses one that presents a different key through
  the broker; a first connection by ID shows the key's fingerprint. Its session bar shows the path
  ("Tailscale", "Broker · direct", "Broker · relayed").
- CLI: hosts by ID everywhere, `--via tailscale|broker`, `--password`, `--request-access`,
  `peet broker`, `peet hosts`, and broker IDs in `peet id`. The MCP server's `host` takes IDs too.
- Every device has a key (`peet id`), proven in every connection, and a host can admit a device
  by key (`[allow] devices`).

### Changed

- The viewer, CLI and MCP server keep `client.toml` (the broker) and `known_hosts.toml` in
  `%LOCALAPPDATA%\PeetConnect`.
- The binaries are larger (about 16 MB for the host and CLI, 23 MB for the viewer): the second
  network stack.

## 0.4.3 - 2026-11-16

### Fixed

- The unattended-access service still could not control the screen in 0.4.2: its worker
  attached to the desktop without the access right Windows requires for `SendInput`, so every
  mouse and keyboard event was refused. Waking sleeping displays failed the same way.
- A host that cannot inject input now says so in its log, with the Windows error, instead of
  dropping the events silently.

## 0.4.2 - 2026-11-16

### Fixed

- With the unattended-access service installed, viewers could see the screen but not control
  it. The service started its worker as the signed-in user, which could not read the service's
  configuration and exited at once, and the service did not notice the first worker ending, so
  it never started another. The tray then started an ordinary host, whose input Windows blocks
  from reaching programs running as administrator. The worker now runs as SYSTEM, the service
  restarts it whenever it ends (waiting longer each time if it keeps failing) and logs why it
  stopped, and the tray leaves the hosting to the service.
- Locking or unlocking the host no longer restarts the service's worker and drops viewers.

## 0.4.1 - 2026-11-16

### Fixed

- Hosts with Intel graphics sent no video: the viewer opened a see-through window and the
  host logged `os error 0x8000ffff: Catastrophic failure`. The Intel Quick Sync encoder
  renegotiates its output on the first frame, and the host now waits for it to do so.
- The viewer showed two cursors during a session: the local one, and the host's drawn one
  session-bar height too low. The local cursor is now hidden over the video and the host's
  cursor (with its shape, such as a hand over links) follows the mouse without lag.
- Encoder errors in the host log now name the call that failed.

## 0.4.0 - 2026-11-15

### Added

- The viewer's home screen shows saved computers (pinned first, then recent) as cards with a
  preview of the host's primary display, saved while connected and kept in
  `%LOCALAPPDATA%\PeetConnect\thumbs`. The rest of the tailnet is listed underneath, and the
  address box doubles as a search that filters both; Enter connects to the one match.
- Rename computers. A details panel (pencil or "…" on a card or tailnet row) has an editable
  name, the host's address, OS and status, a pin toggle, and "forget". Names are stored under
  `[names]` in `viewer.toml` and are used in the session bar and window title.

### Changed

- New session toolbar with icons and tooltips: host name with a latency, frame-rate and
  bitrate readout, a display switcher, a window button showing the app being streamed, and
  match-size, fullscreen and disconnect buttons.
- Frame rate and bitrate moved into a popover on the home screen; the PIN box appears when a
  host asks for one or from the lock button.
- A session started from a bare address picks up the host's name once connected.

## 0.3.0 - 2026-11-15

### Added

- Single-window streaming. The viewer's "window ▾" chip (or Ctrl+Alt+W) lists the host's
  windows; pick one to stream just that window instead of a monitor. Moves are followed, a
  minimised or closed window is shown as such, and input brings the window to the front.
  "Match size" resizes the host window to the viewer's, or the viewer to the window.
- `peet windows`, `peet focus`, `peet resize` and `peet screenshot --window` on the command
  line, and the same in the MCP server (`peet_windows`, `peet_focus_window`,
  `peet_resize_window`, `peet_screenshot` with `window`).
- Host settings under `[video]`: `window_popups` (include the app's menus and popups, default
  on) and `window_capture = "crop"` (cut the window out of the monitor capture).
- The host wakes the displays and keeps them on while a viewer is connected
  (`[video] wake_display`).

### Changed

- Protocol version 2. 0.3.0 cannot talk to 0.2.x, so update the host and the viewers together.
  Installed copies update themselves, but a machine that has not updated yet cannot connect
  until it does.
- Windows Graphics Capture is used for monitors when Desktop Duplication is unavailable, before
  falling back to GDI. Still frames are sent as keyframes, so a quiet screen recovers from
  packet loss.
- The unattended-access service streams windows by cutting them out of the monitor capture,
  because Windows Graphics Capture does not work for the SYSTEM account.

## 0.2.1 - 2026-11-13

### Added

- Automatic updates. Installed copies check GitHub for a newer signed release, download it in
  the background and install it silently once no viewer is connected and no viewer window or
  `peet` command is running. Per-user installs are updated by the tray, which can switch to
  notify-only ("Install updates automatically"); per-machine installs are updated by the service
  (`[update] automatic = false` in host.toml to wait instead). `peet update` installs now and
  `peet update --check` only reports. Installs of 0.2.0 have to be updated by hand once.

## 0.2.0 - 2026-11-13

First packaged release.

### Added

- Windows installer (`PeetConnect-<version>-setup.exe`) with the viewer, host, tray app and
  `peet` command-line tool. Installs for the current user without administrator rights, or for
  everyone (as administrator) with the optional unattended-access service. A portable zip is
  attached too.
- Viewer: home screen with tailnet devices, favourites and recent connections; several monitors
  at once, laid out as on the host; hardware H.264 decode presented through DirectComposition.
- Host: authorises viewers by Tailscale identity (users, ACL tags, nodes) with an optional PIN;
  hardware H.264 encode; mouse, keyboard and clipboard; runs as a console app or a Windows
  service that follows the active session.
- Tray app: status icon, connected viewers with disconnect, pause new connections,
  connect/disconnect notifications, start with Windows.
- `peet` command line and MCP server so agents can see and drive a host without a window.

### Requirements

- Windows 10 1809 or later, x64, with Tailscale. Windows N editions need the Media Feature Pack
  (Settings > Apps > Optional features) for H.264 encoding and decoding.

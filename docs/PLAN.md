# PeetConnect — Architecture and Plan

Remote desktop (AnyDesk/RustDesk class), optimised for latency, UX and automation.
Windows first, then Linux (M10); Android later. MIT licensed, clean room.

## Decisions (2026-11-12)

| Topic | Decision |
|---|---|
| Language | Rust end to end |
| Viewer UI | GPUI (Zed's UI framework) for chrome. Video is presented by our own D3D11 swap chain on a DirectComposition visual attached beneath GPUI's window, showing through a transparent region (decided in M2; GPUI's image path and plain child HWNDs both ruled out) |
| Transport | QUIC (quinn) over Tailscale only in v1. Off the tailnet: iroh through a self-hosted broker (M9, planned 2026-11-28) |
| Auth | Tailscale identity via LocalAPI `whois` on the peer address, plus an allow-list (tailnet users / tags / node IDs) and optional per-host PIN. No account system of our own. Off the tailnet: paired device keys (M9) |
| Unattended access | In v1. Host runs as a Windows service (SYSTEM) with a per-session helper for capture, input, clipboard and secure desktop |
| Codec | H.264 hardware encode/decode via Media Foundation (NVENC/AMF/QSV through MF transforms), openh264 software fallback (BSD). Lossless PNG/zstd path for screenshots. HEVC/AV1 negotiated later |
| Agent-friendliness | Local control API (named pipe / Unix socket, token-authed), `peet` CLI, MCP server, headless viewer that can screenshot and send input without a window |
| Audio | Deferred |
| Multi-monitor | Priority. Each monitor is its own stream; viewer can show one or all |
| Multi-viewer per host | Low priority, but protocol must not preclude it |
| Audience | Personal first, distributable later: installer, code signing and auto-update designed for but not built in v1 |
| Licensing | MIT. No AGPL/GPL deps (no scrap, hbb_common, x264, ffmpeg-GPL builds) |

## Topology

```
 Viewer machine                               Host machine
 ┌──────────────────────┐                     ┌────────────────────────────────┐
 │ peet-viewer (GPUI)   │                     │ peet-host service (SYSTEM)     │
 │ peet CLI / MCP       │── QUIC/Tailscale ──▶│   ├─ listener + auth (whois)   │
 │ peet-core (client)   │   udp :7735         │   ├─ session manager           │
 └──────────────────────┘                     │   └─ spawns per-session helper │
                                              │ peet-host-helper (user/winlogon│
                                              │   desktop): capture, encode,   │
                                              │   input, clipboard, cursor     │
                                              │ peet-tray (user): status UI    │
                                              └────────────────────────────────┘
```

Service ↔ helper communicate over a local named pipe with shared-memory frame handoff
(or the helper owns the QUIC connection's media streams directly; decide in M4).

## Crate layout (Cargo workspace)

```
crates/
  peet-proto      Wire protocol: message types, versioning, codec negotiation (serde + postcard
                  or prost). Shared by every binary. No platform code.
  peet-tailscale  Tailscale LocalAPI client (status, whois) over named pipe / Unix socket.
  peet-transport  QUIC session over quinn. Stream roles: control, video[n], input, clipboard,
                  file, audio(reserved).
  peet-capture    trait Capturer { monitors(), next_frame() -> Frame{texture|cpu, dirty, cursor} }
                  windows: DXGI Desktop Duplication; GDI fallback. linux: KWin screencasts via PipeWire, image copy on Hyprland.
  peet-codec      trait Encoder / Decoder. windows: Media Foundation H.264 HW. openh264 fallback.
                  PNG/zstd lossless for stills.
  peet-input      trait InputInjector. windows: SendInput, layout/modifier handling, DPI mapping.
  peet-platform   Windows service plumbing, session enumeration, CreateProcessAsUser,
                  desktop switching (SetThreadDesktop), token handling.
  peet-core       Client-side session engine: connect, negotiate, decode, present callbacks,
                  input send, clipboard, file transfer. UI-agnostic; used by viewer, CLI, MCP.
  peet-control    Local control API (named pipe) and its typed client. Used by CLI, MCP, tray.
bins/
  peet-host         Windows service + `--console` mode for dev
  peet-host-helper  Per-session capture/input process
  peet-tray         User tray app: status, sessions, notifications
  peet-viewer       GPUI app
  peet              CLI: list peers, connect, screenshot, input, clipboard, file, status
  peet-mcp          MCP server wrapping peet-core / peet-control
```

## Protocol sketch

- Handshake on control stream: version, capabilities (codecs, monitors, features), auth result.
- Video: one unidirectional QUIC stream per monitor; frames are `{monitor_id, seq, pts, keyframe, codec, dirty_rects, data}`.
  Keyframe on request. Adaptive bitrate from QUIC RTT/loss stats.
- Cursor: separate small messages (shape + position), never baked into video.
- Input: datagram or ordered stream (ordered — key order matters). Absolute coords in host monitor space.
- Clipboard: text first, images/files later. File transfer: own stream, chunked, resumable.
- Still capture: `Screenshot{monitor, format: png|jpeg|raw}` request/response for agents, independent of the video stream.

## Milestones

Each milestone ends with something runnable and testable alone.

**M0 — Skeleton. Done 2026-11-12.** Workspace, CI (fmt, clippy, test on Windows + Ubuntu),
MIT licence, `peet-proto` types + framing, `peet-tailscale` LocalAPI client, `peet` CLI with
`peers`, `whoami`, `whois`, `version` (all with `--json`). Exit met: `peet peers` lists tailnet devices.

Notes from M0: on Windows the LocalAPI named pipe must be opened with `SECURITY_IMPERSONATION`
or tailscaled returns 401 (tokio's default is identification-only). `whois` returns 404 for
non-tailnet addresses; the host treats that as "not authorised".

**M1 — Capture + encode, offline. Done 2026-11-12.** `peet-capture` (DXGI Desktop Duplication
via `DuplicateOutput1`, GDI fallback with GPU upload, monitor enumeration with DPI/adapter),
`peet-codec` (Media Foundation H.264 hardware/software with async-MFT event loop and D3D11
zero-copy via video-processor BGRA→NV12, openh264 fallback, CPU NV12 conversion),
`peet-bench` (per-monitor capture+encode benchmark with animated stimulus windows, raw
duplication probe, encoder listing). Exit met: playable .h264 per monitor, verified by decoding.

Results on the dev box (RTX 4070 SUPER, 1080p per monitor, release build):

| Path | capture | encode | notes |
|---|---|---|---|
| GDI → GPU upload → NVENC (zero-copy NV12) | ~14–17 ms | ~3.5 ms | 2 monitors in parallel at 30+ fps, 1.5% total CPU |
| GDI → CPU NV12 → Microsoft H264 MFT | ~20 ms | ~6 ms | software encoder is fine for 1080p |
| GDI → CPU NV12 → NVENC (system memory) | ~20 ms | ~7 ms | |
| GDI → openh264 | ~20 ms | ~35 ms | no NASM; fallback only |

**Open issue from M1:** on the dev box DXGI Desktop Duplication delivers *no frames at all*
(every `AcquireNextFrame` times out, including the first), for both our code and an
independent implementation (Python `dxcam`). GDI works, so this is machine/driver/OS state
(Windows 11 26H2 build 26300, NVIDIA 32.0.16.1692), not a code bug. Consequences: the host
needs a capture watchdog that falls back to GDI (the bench already does this), and we should
evaluate Windows.Graphics.Capture as a third backend. DXGI timings are therefore still
unmeasured here; expect ~1 ms per frame when it works.
*Probable cause, found 2026-11-14:* the displays had gone to sleep. After a long idle
DWM composes only a few times a second, DXGI delivers nothing and WGC about 4 fps; a
zero-distance mouse move brings both back to full rate. The host now wakes the displays at
session start and keeps them on (see M8, frame rate).

**M2 — Loopback viewer + GPUI spike. Done 2026-11-12.** `peet-codec` gained a Media Foundation
H.264 decoder with DXVA output (NV12 D3D11 textures) and a general `GpuConverter`
(convert/scale between BGRA and NV12, blit into any render target). `peet-capture` gained
`FrameSource` (DXGI with GDI watchdog fallback, shared by bench and viewer). `peet-viewer`
is a GPUI app running capture→encode→decode→present in-process with two presenters.

Measured (RTX 4070 SUPER, GDI capture at ~25 ms is the bottleneck, release build):

| Presenter | 1080p | 4K (upscaled) | Verdict |
|---|---|---|---|
| GPUI `img` element (NV12→BGRA→staging readback→`RenderImage`) | 7–9 ms/frame, pipeline drops to 22 fps, +25 ms UI latency | 23–40 ms/frame, pipeline drops to 10 fps | rejected |
| Child HWND with own swap chain | never visible | never visible | rejected: GPUI's window is `WS_EX_NOREDIRECTIONBITMAP`, children have no surface |
| **DirectComposition visual under GPUI** (NV12→BGRA by video processor→copy to back buffer) | 0.1 ms/frame, 30 fps (capture-bound) | 0.1 ms/frame, 30 fps | **chosen** |

Decode costs 0.25 ms per frame at both sizes (DXVA). Capture-to-present is capture + encode +
one vsync. GPUI renders its chrome at 60 fps over the video; input goes to GPUI as normal.

Design that follows: the viewer opens its GPUI window with a transparent background, leaves
the video element unpainted, publishes the HWND and the element's physical-pixel bounds, and
the video thread owns a composition target (`topmost = false`; GPUI holds the topmost one),
a visual and a flip-model swap chain sized to the bounds. Multi-monitor views are more
visuals on the same target.

**M3 — Network. Done 2026-11-12.** `peet-transport` (quinn 0.11, rustls/ring, self-signed
cert per host start, any-cert client verifier because Tailscale is the trust layer, one tag
byte per stream, length-prefixed postcard frames). `peet-core` (client session: handshake,
control writer/reader, ping/RTT, per-stream video readers, screenshot request/response,
lazily opened input stream). `peet-host` (whois authorisation with allow-list by user, tag,
node or whole tailnet, optional PIN, per-monitor capture+encode thread feeding a
unidirectional QUIC stream, skip-capture-when-queue-full with AIMD bitrate control via
`ICodecAPI` mid-stream, keyframe on request, cursor position+shape out of band, PNG
screenshots on a blocking thread, TOML config). Viewer `--connect` mode decodes on its own
thread, requests a keyframe on sequence gaps or decode errors, draws the remote cursor as a
GPUI image mapped through the presenter's letterbox, and switches monitors on keys 1-9.
`peet monitors` and `peet screenshot` exercise the same core headlessly.

Verified on one machine by connecting to its own Tailscale IP (tailscaled answers `whois`
for the local node): 1080p at 58 fps viewer-side, ~5 Mbit/s, 1.1 ms decode, under 1 ms RTT.
Loopback (127.0.0.1) is rejected unless `--allow-local`. Not yet verified: a second tailnet
machine, real packet loss, and the keyboard monitor switch (UI automation could not focus
the GPUI window; the code path is the same `SetStream` the CLI exercises).

Interesting: DXGI duplication delivered frames to `peet-host` on the dev box at 54 fps, where
`peet-bench` saw none in M1. The watchdog fallback stays.

**M4 — Input + service.** (in progress)

Done: `peet-input` injects mouse move/button/wheel, scancode keys and Unicode text via
`SendInput`, with a layout-independent key-name table. The host injects every event from the
input stream on a dedicated blocking thread. `peet-core` gained an input flush barrier so
one-shot senders can be sure events reached the wire before closing. The CLI gained
`move`/`click`/`scroll`/`type`/`key` for headless control. The viewer forwards mouse and keyboard,
mapping pointer positions through the inverse of the presenter letterbox; `Ctrl+Alt+1..9` switch
monitors locally, all other keys reach the host. The Windows service (`--service`,
`--install`/`--uninstall`, `scripts/install-service.ps1`) runs as LocalSystem and launches a
worker (`--session-worker`) into the active console session via `CreateProcessAsUser`, respawning
on session change; worker capture and input threads attach to the active input desktop.

Verified: injection end to end against the dev box's own Tailscale IP — a synthetic click
dismissed a firewall dialog and typing/key chords landed in Notepad. Unicode text is paced per
character because the Win11 Notepad RichEdit coalesces a fast `VK_PACKET` burst into a repeat of
the last character. The viewer still renders at 60 fps with input wired.

Not verified: the service at runtime (the dev box has no administrator rights to install one),
secure-desktop capture/injection and the session switch (need a locked machine), and the
viewer's interactive input (the GPUI window cannot be focused from the tool session). Exit
criterion — unattended control of a locked machine — is written but untested.

**M5 — Agent surface.** Done 2026-11-13.

Done: clipboard flows over the control stream — `SetClipboard`/`GetClipboard`/`ClipboardText`
messages, `Control::set_clipboard`/`get_clipboard` in peet-core, host read/write of
`CF_UNICODETEXT` on a blocking thread, and `peet clipboard <host> [--set <text>]`. The `peet mcp`
subcommand runs a Model Context Protocol server on stdio (hand-rolled JSON-RPC 2.0, newline
framed) exposing ten tools: `peet_peers`, `peet_monitors`, `peet_screenshot` (returns a PNG
image content block), `peet_move`, `peet_click`, `peet_scroll`, `peet_type`, `peet_key`,
`peet_clipboard_get`, `peet_clipboard_set`. The server is the local control API and the headless
session store in one: it holds a live QUIC session per host across tool calls (a background task
drains host events so the control reader never stalls) and reconnects lazily on failure. All of
it sits on peet-core, so the CLI, GUI viewer and MCP behave identically.

Verified against the dev box's own Tailscale IP: `initialize`/`tools/list`/`tools/call` all
answer; `peet_screenshot` returns a decodable PNG; clipboard get/set round-trip the real Windows
clipboard including Unicode; and a full headless input loop (click to focus Notepad, `ctrl+a`,
`delete`, `peet_type`) landed the typed Unicode text in the window, confirmed by screenshot.

Note: `peet_type` injects `\n` as a literal Unicode newline, which Notepad does not treat as
Enter; agents send `peet_key enter` for a line break (same semantics as M4 text injection).

Exit met: an agent can drive a remote session with no GUI.

**M6 — Daily-driver UX.** (in progress)

Done: *Reconnect* — the viewer runs sessions back to back with 1/2/4/8/10 s backoff after a
session that once worked is lost; the decode thread survives and resets on a per-connection
generation; the chosen monitor is restored; a host that never answered or rejected us goes
straight back to the home screen with the error. QUIC idle timeout is 6 s (keep-alive 2 s) so a
dead host is noticed quickly. *Clipboard sync* (text) — the host watches the clipboard sequence
number and pushes changes as an unsolicited `ClipboardText`; the viewer writes them locally and
pushes its own changes while active; one last-seen value guards both directions against echo.
*Home screen* — live tailnet device list (3 s refresh via LocalAPI), favourites (star toggle),
recents, an address box, click-to-connect; `Ctrl+Alt+D` or a status-bar button disconnects back
to it. Settings persist in `%APPDATA%\PeetConnect\viewer.toml` (fps, bitrate, favourites,
recents). `--loopback` now selects the M2 test rig; no arguments opens the home screen.
*Multi-monitor layout* — `Ctrl+Alt+0` streams every monitor at once, laid out as on the host
(uniformly scaled, centred); `Ctrl+Alt+<n>` goes back to one. The presenter keeps its single
composition swap chain and gives each visible monitor its own GPU converter whose output lands
in that monitor's tile; every present clears the back buffer and composites the latest tile of
each monitor. The presenter publishes the tile rectangles, and the UI maps pointer positions and
places the remote cursor through them (outside every tile the nearest one is used, clamped), so
input works across monitors. The decoder keeps one H.264 decoder per visible monitor.

Verified on the dev box's own Tailscale IP: kill-and-restart of the host reconnected in ~11 s with
a rebuilt decoder; a host-side clipboard change arrived at the viewer; the home screen was driven
end to end by injected input (click the address box, scancode-type the IP, Enter → 60 fps session,
`Ctrl+Alt+D` → home with the new recent); `Ctrl+Alt+0` showed both dev-box monitors side by
side at 60 fps and `Ctrl+Alt+2` returned to one (second decoder created, first stream disabled on
the host). Finding: GPUI ignores `VK_PACKET` key events, so
`peet type` cannot type into a GPUI window (use `peet key` scancodes); physical keyboards are
unaffected. Injected clicks do activate the GPUI window, which lifts the old "cannot focus the
viewer from automation" limit for keyboard testing.

**Second machine, 2026-11-13.** First real cross-machine test: release binaries Taildropped to
DESKTOP-ER4U7GP (Windows 11, AMD iGPU + RTX 4060 Ti, three monitors: 3840x2160 at 150%, 1920x1080,
and a 1080x1920 portrait), host started there as `--console` by a non-admin user with no firewall
rule added. From FUTURA-GPC over Tailscale (rtt ~18 ms): `peet monitors` and PNG screenshots of all
three monitors worked with no firewall prompt; clipboard set/get round-tripped; `win+r`, typing
and Enter opened Notepad on the remote and a paced Unicode sentence landed intact; the viewer
decoded the 4K primary (DXGI + NVIDIA MFT on the host, 0.24 ms decode here) and `Ctrl+Alt+0` laid
all three monitors out correctly including the portrait one, each stream on DXGI + NVENC. Fix that
came out of it: QUIC path-MTU probing produced WSAEMSGSIZE warnings on both ends because
Tailscale's MTU is 1280; probing is now disabled and the 1200-byte initial MTU is kept.
Observed but not yet tuned: the 4K stream ran at ~19 fps host-side on that machine.

*Polish (2026-11-13)* — a connecting/reconnecting card over the video with a cancel button
(Escape also cancels while not yet connected); host rejections rendered in plain words with the
reject reason carried in `RemoteStatus`, and a PIN box on the home screen that a `PinRequired` or
`PinIncorrect` answer activates (Tab switches boxes, Enter retries); frame-rate and bitrate preset
chips on the home screen, persisted; a session bar with clickable monitor pills, "all",
fullscreen and disconnect; `Ctrl+Alt+F` fullscreen with the bar hidden until the pointer touches
the top edge; the window title names the host. Verified on the dev box by driving the viewer
through the host: PIN rejection, PIN retry, pills, fullscreen reveal, host kill showing
"Reconnecting" and recovering, disconnect to home.

*App icon (2026-11-13)* — `assets/icon.svg`: a P whose bowl is a screen, on the red rounded square, drawn on a 16 px grid with a flat variant for small frames. `cargo xtask icons` renders a 10-frame `.ico` (16–256) with resvg; `peet-winres` embeds it as icon resource 1 (the ID GPUI's window class loads, so it reaches the taskbar and Alt+Tab) plus VERSIONINFO in the viewer, host and CLI. Verified: Explorer icon, window-class icon and file-properties description on all three exes.

*Host tray app (2026-11-13)* — `peet-control` is the local control API from the plan: JSON lines
over `\\.\pipe\peetconnect-host` (protected DACL: SYSTEM, administrators, owner, interactive
users; no remote clients; first-instance only). The serving process (console host or service
worker) pushes a full `HostStatus` on every change plus `Notice`s (connected, disconnected,
rejected) and accepts `Disconnect`, `SetPaused`, `Shutdown` (console only). `peet-tray` is plain
Win32: hidden top-level window, `Shell_NotifyIcon` v4 with state icons (resources 2-4 generated by
`cargo xtask icons`), `TrackPopupMenu`, balloon notifications, HKCU Run key; a control-link thread
reconnects to the pipe and posts updates to the window. It starts `peet-host --console` itself if
no host appears within 1.5 s. Protocol: `RejectReason::Paused`; a host-initiated `Disconnect` now
reaches peet-core consumers as `Event::EndedByHost`, which the viewer treats as final rather than
reconnecting. Verified on the dev box against its own Tailscale IP: tray auto-started the host,
status and notices over the pipe, pause rejecting a new viewer with `Paused`, and a pipe
`Disconnect` ending a live viewer session with "the host ended the session" and no reconnect. Not
verified by the agent: the menu and notifications on screen (the session cannot drive the shell
without disturbing the user). Known: a one-shot CLI exits before its QUIC close frame leaves, so
the host sees it leave only at the 6 s idle timeout.

Not done: file transfer, per-monitor bitrate budgeting in all-monitors mode (each
stream keeps the full cap), remembering a PIN per host. Exit — replaces AnyDesk for personal use — is close for the viewer side; the service still
needs an administrator to verify unattended use (neither test machine's user is one).

**M7 — Packaging, releases and updates.** (in progress) One Inno Setup installer for all binaries,
per-user by default and per-machine with the service when run as administrator; tag-triggered
release builds on GitHub Actions; a signed update manifest on GitHub Releases, applied
automatically when idle. How it works now: [PACKAGING.md](PACKAGING.md). Channels, going back and the
Linux download came later (see M11).

*Work items 1–2 (2026-11-13)* — Versions: every binary already had `--version` except the tray,
which has no console, so its menu header shows its version instead (and the host's when they
differ). Service configuration: the service and its worker read
`%ProgramData%\PeetConnect\host.toml` and log to `%ProgramData%\PeetConnect\logs` (`service.log`,
`host.log`); `HostStatus.log_path` tells the tray. `--install` stores only `--service` (and an
explicit `--config`) in the service command line, writes the given flags into a new file, and
refuses flags when the file already exists. The folder is reset to Administrators-owned with
SYSTEM/Administrators full control and Users read (`TreeResetNamedSecurityInfoW`, so a folder a
user pre-created is taken over), and `host.toml` is SYSTEM/Administrators only because it may hold
the PIN; the service repairs this at every start. Tray: "Open configuration" opens Notepad
elevated and "Restart service" runs an elevated `Restart-Service` when the host is the service.
Verified: config round-trip test; unelevated `--install` fails cleanly at taking ownership; a
hand-started `--session-worker` with `ProgramData` redirected read the machine file, logged to
`logs\host.log` and reported both paths over the pipe. Not verified: an elevated install and the
real service (no administrator on either test machine).

*Work item 3 (2026-11-13)* — `packaging/peetconnect.iss` (Inno Setup 6.7) and `cargo xtask dist`
(release build of the four shipped binaries, `target/dist/stage`, a portable zip via bsdtar, and
ISCC with the workspace version; `--no-build`, `--no-installer`; CI runs the latter). Installer:
8.6 MB. Per-user by default, per-machine through Inno's install-mode dialog; tasks for sign-in
start (the tray's own Run value), PATH (HKCU or HKLM `Environment`, removed exactly on
uninstall) and, per-machine only, the service with an allowed-logins/PIN page (or
`/ALLOWUSERS=` and `/PIN=` silently) that is skipped when `host.toml` already exists. Before
copying, it posts `WM_CLOSE` to the tray window (which stops the host it started) and stops the
service; Restart Manager (`CloseApplications=force`) handles anything else. `/UPDATE` keeps earlier
choices and does not re-apply tasks, so a sign-in entry turned off in the tray stays off. A
per-machine install offers to remove a per-user copy first; a per-user install refuses while a
per-machine one exists. It offers the Tailscale download page when Tailscale is missing.
Uninstall stops the tray and service, removes the service, the Run value (when it points at this
install) and the PATH entry, and asks before deleting settings. The tray now handles
`WM_ENDSESSION` by stopping its host before it exits. Verified per-user on the dev box, all
silent: fresh install over a running dev tray (closed, installed tray relaunched, files,
shortcuts, Run value, PATH, uninstall key), `/UPDATE` over the running installed tray (closed
before Restart Manager looked, relaunched, removed Run value not restored), uninstall (folder,
key, shortcuts, Run value and PATH exactly restored, `host.toml` kept). Not verified: the
interactive wizard pages and the per-machine mode with the service (no administrator).

*Work item 4 (2026-11-13)* — `release.yml` (tag `v*` → check tag, Inno Setup, `xtask dist`,
installer smoke test, signed manifest, provenance attestation, draft release; pre-release versions
marked prerelease). `cargo xtask release <version>` (version, lock file, CHANGELOG, commit, tag),
`manifest` (`latest.json` + ed25519 `latest.json.sig` + `SHA256SUMS`, checked against the committed
`packaging/update-key.pub`), `keygen` (will not replace an existing public key), `check-tag`,
`notes`. Update key generated 2026-11-13; private key kept outside the repository. Verified
locally: manifest signed and verified with the real key, a wrong key rejected, the release command
dry-run in a throwaway worktree (commit, tag, version, lock file, CHANGELOG, notes; older version
refused). First run: `v0.2.0` (2026-11-13) built, smoke-tested and produced a draft release
with the installer, zip, `latest.json(.sig)` and `SHA256SUMS`; the installer's hash and size
matched the manifest. Decided the same day: openh264 stays out of release builds (see "Known hard
parts").

*Work item 5 (2026-11-13)* — `crates/peet-update`: manifest fetch over WinHTTP (system TLS and
proxy, follows GitHub's redirect), ed25519 check against the compiled-in key, semver comparison,
download with size and SHA-256 check (file held open read-only from verification to launch),
install-folder detection from Inno's uninstall key (dev builds and portable copies never update),
blocking processes (`peet-viewer.exe`, `peet.exe` from the install folder), detached installer
launch. Tray (per-user): checks 2 min after start then every 6 h plus jitter, installs silently
when idle, "Install now", "Check for updates", "Install updates automatically" (HKCU), "Updated
to …" balloon from `HKCU\Software\PeetConnect\LastVersion`, nag after 3 days, failures quiet for a
day. Service (per-machine): same schedule, stages in `%ProgramData%\PeetConnect\updates`, writes
`update.json` for the tray, which quits when it says `installing`; the restarted service starts
the trays again in their sessions; `[update] automatic` in host.toml. `peet update [--check]`.
`PEETCONNECT_UPDATE_MANIFEST` overrides the manifest URL for testing (signature still required).
Verified on this machine: a per-user 0.2.0 install found a locally served, really signed
`0.2.1-test.1`, downloaded, verified, installed it silently and came back with tray and host;
`peet update --check` against GitHub. Not verified: the per-machine path (no administrator), and a
real release (needs `v0.2.1`; installs of the published 0.2.0 have no updater and update by hand
once).

**M8 — Single-window streaming. Done 2026-11-14.** Stream one host window instead of a whole monitor,
so a remote app (an editor, T3 Code) can be watched and driven as if it ran locally. Researched
2026-11-13.

*Capture choice.* Windows.Graphics.Capture (WGC) created from an `HWND`
(`IGraphicsCaptureItemInterop::CreateForWindow`). It reads the window's DWM surface, so a window
keeps updating while other windows cover it, and frames arrive as D3D11 textures on our device,
so the zero-copy NV12 encode path is unchanged. Rejected: DXGI cropped to the window rectangle
(shows whatever covers the window, and delivers nothing on the dev box), `PrintWindow` (CPU,
slow; kept in mind for one-off screenshots), GDI `BitBlt` from the window DC (no DWM content).
WGC monitor capture (`CreateForMonitor`) is the same code, and is the third backend M1 asked
for, so it comes first.

*Limits, accepted.* Minimised windows are not rendered by DWM: no frames until restored (offer
a restore, or show the last frame marked "minimised"). Menus, tooltips and dropdowns are separate
top-level windows; `GraphicsCaptureSession.IncludeSecondaryWindows` (Windows 11 24H2+) pulls in
the window's popups, older builds miss them. Windows excluded from capture
(`WDA_EXCLUDEFROMCAPTURE`) come out black. Cloaked windows (other virtual desktops) are listed as
unavailable. Input still goes through `SendInput` in desktop coordinates, so the window must be
in front to receive it: watching works when covered, and the first input to a window stream
brings it to the foreground. Posting input messages straight to the `HWND` is rejected (Chromium
and Electron ignore much of it). WGC does not work from the SYSTEM service worker, so window
streams there are cut out of the monitor capture instead (see "WGC as SYSTEM" after item 6).

*Work items.*
1. WGC spike in `peet-capture` and `peet-bench`: `Backend::Wgc` for monitors, window
   enumeration, window capture into a fixed-size texture, and bench measurements (capture time,
   frame cadence, covered and minimised windows, border, secondary windows). Decide whether
   `Auto` becomes DXGI → WGC → GDI.
2. Protocol v2: a stream source (monitor or window) replaces `MonitorId` in `VideoFrame`,
   `SetStream`, `RequestKeyframe`, `StreamStats` and `ScreenshotRequest`; `ListWindows` /
   `Windows`; `WindowChanged` (moved or resized, minimised, closed); `Feature::WindowCapture`.
3. Host: streams keyed by source; on resize, debounce then restart the encoder at the new even
   size with a keyframe; end the stream when the window closes; bring the window forward on
   first input; window bounds from `DWMWA_EXTENDED_FRAME_BOUNDS` (the window rectangle includes
   invisible resize borders).
4. CLI and MCP: `peet windows`, `peet screenshot --window <title>`.
5. Viewer: window picker beside the monitor picker; a window is one tile in `present.rs`.
6. Polish: size the viewer to the remote window at 1:1, mirror its title, resize the
   remote window when the viewer is resized.

*Work item 1 (2026-11-13)* — `peet-capture`: `WgcCapturer` (free-threaded frame pool,
`FrameArrived` wakes `acquire`, newest frame copied into a fixed even-sized BGRA texture, pool
recreated on resize with `content_size()` reporting the real size, `CaptureError::Closed` when the
window goes), `Backend::Wgc` in `FrameSource` (host accepts `capture = "wgc"`), and
`enumerate_windows` / `describe_window` (`WindowDesc`). `peet-bench`: `--capture wgc`, `windows`,
and `window [--target] [--occlude] [--minimize]`, which captures the bench's own animated window
(or a named one) through clear / covered / minimised phases; the cover is a grey topmost window
owned by a child process, and the bench samples the centre pixel to see whether it leaked in.
Measured on DESKTOP-ER4U7GP (RTX 4060 Ti, build 26300, NVENC, release build):

| Capture | 1080p monitor | 4K monitor |
|---|---|---|
| WGC | 39 fps (limited by the stimulus repaint rate; same at a 240 fps cap), 9.5% of a core | 50 fps, 10.8% of a core |
| GDI | 59.5 fps (copies every slot, changed or not), 32% of a core | 18.7 fps, 41% of a core |

Findings: (1) Covered windows capture normally: cover from another process visible in 0/110
frames, frame rate unchanged. (2) `IncludeSecondaryWindows` composites in *any* top-level window
of the same process that overlaps, not only popups: a same-process cover was visible in 114/114
frames with it on, 0/117 off. For a multi-window app that means its other windows can appear in
the stream; keep it on for menus, but expose it. (3) Minimised: no frames at all. (4) Borderless
access is granted to the unpackaged bench without a prompt; decoded frames have no yellow border.
`IncludeSecondaryWindows` and `MinUpdateInterval` are both accepted on this build. (5) The capture
content size equals `DWMWA_EXTENDED_FRAME_BOUNDS` exactly; `GetWindowRect` is larger by the
invisible borders (22 px on a maximised T3 Code window). (6) An idle window delivers one frame at
start, then nothing until it changes. The host only applies a keyframe request when a new frame
arrives, so a viewer that joins or loses packets on a still window (or a still desktop under DXGI,
the same latent bug) waits for the next change; the stream thread must re-encode the last texture
on a keyframe request, and a slow refresh would help too. All `.h264` outputs decode with ffprobe
at the expected frame counts.

*Follow-up (2026-11-13)* — Keyframes on a still screen: the stream thread now re-encodes the last
captured texture when a keyframe is requested and no new frame has arrived (and forgets the
texture on `AccessLost`, when the source is rebuilt). Verified against a loopback test host with
`capture = "wgc"` on two still monitors (1 frame in 3 s each): five keyframe requests per monitor
answered in 50–110 ms. `Auto` is now DXGI → WGC → GDI, each step after 1.5 s without a frame;
the service worker (`follow_desktop`) uses `Backend::AutoNoWgc`, the old DXGI → GDI chain, until
WGC is tested from SYSTEM and across a secure-desktop switch. Verified by forcing DXGI silent
(temporary patch, reverted): the bench switched to WGC after 1.5 s and ran at 44 fps. Note: DXGI
Desktop Duplication now delivers frames on the dev box (39 fps on DISPLAY2), so `Auto` stays on
DXGI there. The M1 open issue was probably sleeping displays; see the frame-rate note below.

*Work items 2–4 (2026-11-13)* — Protocol v2 (`PROTOCOL_VERSION` 2; hellos unchanged, so a v1
peer gets a clean `UnsupportedProtocolVersion`): `SourceId::{Monitor, Window}` in `VideoFrame`,
`SetStream`, `RequestKeyframe`, `StreamStats`, `ScreenshotRequest`; `WindowInfo`,
`ListWindows`/`Windows`, `WindowChanged { Bounds | Minimized | Restored | Closed }`,
`FocusWindow`, `Feature::WindowCapture` (advertised when WGC is available). Host: `VideoStream`
over a monitor `FrameSource` or a window `WgcCapturer`; the window thread polls position and
state every 100 ms and reports changes, rebuilds capture and encoder 300 ms after a resize
settles (new keyframe at the new even size), and ends the stream with `Closed`. Cursor updates
are offset by the window's position. `FocusWindow` restores and foregrounds the window, tapping
Alt to get past the foreground lock when needed. Window screenshots go through WGC.
`GraphicsCaptureItem.Closed` did not fire when the test window closed, so `WgcCapturer` also
checks `IsWindow` whenever an acquire times out. Client: `peet-core` `list_windows`,
`focus_window`, and `set_stream`/`request_keyframe`/`screenshot` take `impl Into<SourceId>`;
CLI `peet windows`, `peet focus <window>`, `peet screenshot --window <id|title>`; MCP
`peet_windows`, `peet_focus_window`, `peet_screenshot { window }`. The viewer spoke v2 but
streamed monitors only until item 5. `peet-bench testwindow` (hidden) opens a titled window that
moves, resizes, minimises, restores and closes itself on a schedule.

Verified against a loopback test host with a throwaway client probe: the test window listed,
screenshotted (782x590, frame and title bar included, no border), streamed at ~26 fps; move
reported as `Bounds`; resize to 1001x701 produced `Bounds`, then frames at 982x692 starting with a
keyframe; `Minimized` (frames stop) and `Restored` (frames resume); `Closed` within ~100 ms of
the window closing. CLI: `peet windows` listed it; `peet screenshot --window` under a grey cover
from another process returned the window's own content; `peet focus` on the minimised window
restored it and took the foreground from another app. MCP: tools listed, `peet_windows` returned
16 windows, `peet_screenshot { window: "Task Manager" }` returned a PNG. Compatibility: v0.2.0
viewers and hosts cannot talk to this build; ship host and viewer together.

*Work item 5 (2026-11-13)* — viewer. The presenter lays out `View`s (a source and its desktop
bounds) instead of monitors, so a window is one letterboxed tile and pointer mapping and the
cursor overlay work unchanged (the host's cursor positions are desktop coordinates). The bar
gets a "window ▾" chip (Ctrl+Alt+W) opening a list of host windows (title, process, minimised);
picking one stops the monitor streams and starts the window's; the monitor chips, or "desktop"
on a single-monitor host, go back. `WindowChanged` keeps the shown window's bounds current, and
the UI maps the pointer with those bounds, since a dragged window may send no new frame. A
minimised window gets a card with "restore" (sends `FocusWindow`); a closed one gets "show
desktop". Both offer "pick another window". While a window is shown, any click, key or wheel
event first sends `FocusWindow`, at most every 2 s. The host ignores it when the foreground
window belongs to the same process, so an open menu or dialog is not dismissed. The viewer
title mirrors the remote window's title. `peet-viewer --window <id|title>` opens straight onto a
window, and reconnects return to the shown window. Verified with `peet-bench testwindow` and
`--window`: the stream showed, a move and a resize were followed, the minimised card appeared and
cleared on restore, and the closed card appeared. The picker and input were exercised on
2026-11-14 (see the follow-ups after item 6).

*Frame rate (2026-11-14)*: the host once sent only 1–5 fps of the animated test window, against
~26 fps earlier. Neither covering the window nor the debug build was the cause. The whole
machine was in a slow state after 13 hours idle with the displays asleep:
- Measured: WGC 3.9 fps and DXGI 0 fps, for windows and monitors alike.
- A zero-distance `SendInput` mouse move restored WGC to 43.9 fps and DXGI to 39.2 fps.
- `SetThreadExecutionState(ES_DISPLAY_REQUIRED)` does not wake displays that are already off.
- Not reproduced on demand: turning the displays off with `SC_MONITORPOWER`, 330 s idle past
  the 300 s display timeout, and a further hour of idle all kept capture at 37–40 fps. The slow
  state seems to need the monitors to power down fully, which takes longer.

Fix (`peet-host/src/display.rs`): each session starts with a zero-distance mouse move (input
wakes the displays; the cursor does not move), then holds display-required and system-required
power requests until it ends. `[video] wake_display = false` turns this off. When the displays
were already off, the first frame came about 1 s later (1.5 s against 0.57 s from session start),
while they powered up. The fix rests on the measured recovery after input; it has not been run
against a reproduced slow state.

*Work item 6 (2026-11-13)*:
- **Protocol:** `ResizeWindow { window, width, height }` sets a window's visible size and keeps
  its top-left corner. The host adds the invisible borders, restores a maximised window first,
  refuses a minimised one and enforces at least 64 px a side. The client gets
  `peet-core resize_window` and the CLI `peet resize <host> <window> WxH`.
- **Viewer:** a "match size" toggle, on by default and saved in `viewer.toml` as
  `match_window_size`.
  - When the host window's size changes, including when it is first picked, the viewer resizes
    itself to show it 1:1 within the local display.
  - When the user resizes the viewer, the host window follows once the size has held for 400 ms.
  - Video-area changes within 700 ms of the viewer's own resize are not sent, and sizes within
    2 px count as equal (DPI rounding). So the two never chase each other, and a host window too
    big for the local display is shown scaled down rather than shrunk.
  - Matching is off while fullscreen or maximised.
- **Title:** the viewer title mirrors the remote window (done in item 5).

Verified on a 150% display with `peet-bench testwindow --hold`:
- `peet resize` gave exactly 1000x700.
- Picking the window sized the viewer's video area to 999x699, and nothing was sent back.
- Resizing the host window to 1632x1131 made the viewer follow.
- Shrinking the viewer to a 1182x906 area resized the host window to 1183x906, which then held
  still.

*Follow-ups (2026-11-14)*:
- **MCP:** `peet_resize_window { host, window, width, height }`, like `peet resize`. It refuses
  a minimised window up front, since the host would only log the refusal.
- **Popups setting:** `[video] window_popups` (default true) sets `IncludeSecondaryWindows` for
  window streams and window screenshots. Turn it off when another window of the same app keeps
  showing through (finding 2 of item 1). The setting is host-wide; per-stream control would need
  a protocol change and nothing asks for it yet.
- **Test window input log:** `peet-bench testwindow` prints the clicks and characters it
  receives to stderr, so a test can check that remote input arrived.
- **Bar fix:** a viewer fitted to a narrow window pushed every chip off the bar, because the
  status text would not shrink. The status now truncates, chips keep their size, and the window
  chip reads "window ▾" (the title is already in the status and the viewer's title bar). All
  chips fit at 782 px wide on a 150% display.

Exercised by hand against a loopback test host, driving the viewer with posted mouse, wheel and
key messages:
- The "window ▾" chip opened the picker over a monitor stream.
- The list scrolled, the hover highlight followed the pointer, and clicking "PeetConnect test
  window" switched to it at 41 fps, with the viewer fitted to 782x590 plus the bar.
- A click in the video reached the test window at client (397, 255), which matches the mapping
  (bar, title bar and border subtracted).
- Typed "h" and "i" arrived as characters, after `FocusWindow` brought the window forward.
- `peet_resize_window` resized the window to exactly 900x600.
- With `window_popups = false`, window screenshots still worked.

*WGC as SYSTEM (2026-11-14)*: tested without installing the service. An elevated script
started processes with a copy of `winlogon.exe`'s token, which is SYSTEM in the console session
on `winsta0\default`. That is how the worker runs when it falls back to the service's own token.
- **WGC is unavailable there.** `GraphicsCaptureSession::IsSupported()` returns false, so WGC
  cannot be used at all, for windows or monitors. Desktop Duplication works: a monitor stream
  ran at 44 fps.
- **Fallback, `peet-host/src/crop.rs`:** where WGC is unavailable, a window stream captures the
  monitor under the window's centre and copies out the window's visible rectangle each frame.
  - A move is followed in place.
  - A resize on the same monitor makes a new cut-out texture but keeps the monitor capture.
  - Moving to another monitor rebuilds on that monitor, recreating the device if it is on
    another adapter.
  - Minimised windows deliver no frames and closing is reported, as with WGC.
  - Window screenshots cut the window out of a GDI capture of its monitor.
  - `Feature::WindowCapture` is now always advertised.
  - The cost: the stream shows the screen, so whatever covers the window is in the picture.
    Input brings the window to the front.
- **One duplication per output:** DXGI lets a process duplicate each output only once (a
  second `DuplicateOutput` returns E_INVALIDARG). A cut-out window and a monitor stream of the
  same monitor, or two cut-out windows on it, would collide. Whichever starts second falls back
  to GDI: about 15–19 fps at 4K, against 40 for DXGI. Sharing one duplication per output
  between streams would remove that cost, if it matters.
- **Config:** `[video] window_capture = "crop"` forces the cut-out even where WGC works, for
  testing or when WGC misbehaves.
- **Verified:**
  - As the user with `window_capture = "crop"`:
    - stream at 44 fps, with a move followed;
    - the test window's move, resize (rebuilt at 982x692), minimise, restore and close
      sequence;
    - a jump to DISPLAY2, rebuilt there at 38–40 fps;
    - the screenshot;
    - concurrent monitor and window streams (the second one on GDI).
  - As SYSTEM with no configuration: the window listed, screenshotted (782x591) and streamed
    at 40–46 fps.
- **Seen but not fixed:**
  - A client running as the user could not reach the SYSTEM worker over loopback (connection
    timed out). A client running as SYSTEM could. Remote viewers arrive over the tailnet
    interface instead, so this only affects local testing.
  - `spawn_worker` in `service.rs` prefers the console user's token (`WTSQueryUserToken`) and
    uses the SYSTEM token only when nobody is logged on, although the module doc says the
    worker runs as SYSTEM to reach the secure desktop. As the user, WGC works but the secure
    desktop is out of reach. That decision belongs with the untested service work (M4), not
    M8. Window streams work under either token now.

Still open:
- **The picker lists the viewer itself** when host and viewer share a machine. Picking it gives
  a hall of mirrors. This only happens in loopback testing, so it is left alone.
- **Compatibility:** 0.2.x peers cannot talk to this build (protocol v2), so host and viewer
  ship together, as 0.3.0.

**M9 — Broker.** (planned 2026-11-28) Reach a host that isn't on the tailnet, the way AnyDesk and
RustDesk do. The host registers with a broker and gets a short ID, and a viewer connects by that
ID from anywhere. Tailscale stays the first choice when both ends are on it.

*Decisions (2026-11-28).*

| Topic | Decision |
|---|---|
| Transport off the tailnet | iroh 1.x (MIT/Apache, 1.0 shipped 2026-06-15). It dials by ed25519 public key, punches through NAT and falls back to an encrypted relay. It runs on noq, n0's fork of quinn, so the API is familiar but the types are not ours. MSRV goes to 1.91. Rejected: our own rendezvous and relay on quinn, which is weeks more work for a lower punch rate |
| Broker host | `futura` (Dokploy), with router port forwards and a DNS-only name kept current by a DDNS updater. Free, but relayed sessions use home upload and the broker is down whenever the home line is. A VPS is the fallback if the home line turns out to be CGNAT |
| Host ID | A 9-digit number the broker assigns and binds to the host's key, shown as `123 456 789` |
| Access over the broker | Pairing over Tailscale, an unattended password, and an accept prompt in the host's tray. All three end with the viewer's device key on the host's paired list |

Also rejected: embedding Tailscale (libtailscale) in the host. It would put ad-hoc machines on the
tailnet and bring a Go runtime along.

*Trust model.* The broker path has to replace three things Tailscale gave us.
- Reachability: iroh hole punching, then the relay.
- Encryption: iroh's QUIC TLS runs end to end between viewer and host. The relay forwards packets
  it cannot read.
- Identity: every host and viewer has a persistent ed25519 device key, which is its iroh endpoint
  ID. iroh authenticates both ends by key in the handshake, so the host knows which device called
  and the viewer knows which host answered.

The broker is trusted in one place, the first lookup of an ID, where a malicious broker could
answer with its own key. Three things limit that. A host first reached over Tailscale is pinned
before the broker is asked anything. The viewer shows the host key's fingerprint on first contact
by ID. And the password exchange is a PAKE, so an impostor gets one online guess and nothing it can
replay. After first contact the favourite stores the key, and the viewer refuses a host that
presents a different one.

*Broker (`bins/peet-broker`).* One Linux process, shipped as a Docker image and deployed on Dokploy.
- **Relay.** The `iroh-relay` server crate (1.5 as of 2026-11-19), with an `AccessControl` that
  admits registered device keys only. It must not become an open relay.
- **Directory.** HTTPS and JSON under `/v1`. Each request is signed with the device key over
  method, path, body hash and timestamp. Registering needs an enrolment token from the broker's
  config; it returns an ID (hosts) and adds the key to the relay allow-list (hosts and viewers).
  Lookup maps an ID to a key, name and online state. Hosts heartbeat every 30 s, and "online" means
  a heartbeat in the last 90 s. HTTPS rather than an iroh protocol because a device has to register
  before the relay will carry its traffic, and HTTPS gets out of any network.
- **Storage.** SQLite (`rusqlite`, bundled): devices (key, kind, ID, name, created, last seen) and
  enrolment tokens.
- **Ports on the home router.** None new. The broker sits behind Dokploy's Traefik at
  `peetconnect.biap.cc` on the existing 443 forward, with TLS at Traefik (proven by the spike).
  QAD, later, needs UDP 7842 forwarded and its own certificate.
- **Home LAN.** NAT loopback is off on the home router, and AdGuard already answers `*.biap.cc`
  with futura for LAN and tailnet clients. The clients must resolve through the OS (see the
  spike's DNS finding).

*Host.*
- A `[broker]` table in host.toml:
  ```toml
  [broker]
  url = "https://broker.example.net"
  token = "..."            # enrolment token
  accept_prompt = true     # allow the tray's accept dialog
  password = "argon2id$..." # written by `peet-host --set-password`, not by hand
  ```
- The host key lives in `host.key` (see item 2 for where), SYSTEM and Administrators only for
  the service. The service worker respawns on a session change, reads the same key and
  re-registers within a second or two.
- A second listener, the iroh endpoint (ALPN `peetconnect`; see item 3). The broker is its only relay; n0's
  discovery and relays are off (`presets::Minimal` plus our `RelayMap`). Both listeners hand
  connections to the same `session::run`.
- The tray shows the ID, the broker state (registered, offline, not configured), the paired
  devices with a remove button, and the accept dialog.

*Authorisation.* `Identity` records how the peer arrived: `Tailscale { node, user, tags }` or
`Device { key, label }`. Tailscale connections are checked exactly as today. A broker connection
goes through these steps:
1. If the key is on the paired list, it is accepted.
2. Otherwise the host answers `AuthRequired { methods }`. The methods are password and/or accept,
   depending on config and on whether a tray is connected and the session is unlocked.
3. Password: SPAKE2 (RustCrypto `spake2`, MIT/Apache) over the argon2id-derived secret, bound to
   the connection through TLS keying-material export. Five failures per key in 10 minutes lock
   that key out, and the tray gets a notice for each failure. Success pairs the key.
4. Accept: the host pushes `Notice::AccessRequest { id, name, fingerprint }` down the control
   pipe. The tray offers Accept, Always allow or Deny and replies with `AnswerAccess`. The
   handshake waits up to 60 s while the viewer shows "Waiting for someone at {host} to accept".
   Always allow pairs the key; Accept admits this one session.
5. The PIN, when set, still applies on both paths.

Pairing over Tailscale: the quinn path starts carrying device keys too. The host's server
certificate and a new client certificate from the viewer both hold the device keys, and
`TrustAny` becomes "trust any, but learn the key". When a viewer passes the Tailscale allow-list,
the host records its key, labelled with the tailnet user and node, and `ServerHello` carries the
host's broker ID. After one Tailscale session the viewer's favourite holds the host's ID and
pinned key, so it works off the tailnet with no setup. The host writes paired devices to
`paired.toml`; host.toml stays hand-edited.

*Protocol v3.* `ServerHello::Accepted` gains `broker_id: Option<u32>`. New `ServerHello::AuthRequired
{ methods }`, the SPAKE2 messages, and `RejectReason::{Denied, NoOneToAccept, PasswordLockedOut}`.
Host and viewer ship together again, as 0.5.0.

*Transport.* `peet-transport` gets `Connection`, `SendStream` and `RecvStream` enums with quinn
and iroh variants, covering what the host and core call today: open and accept (bi and uni),
read, write, finish, close, closed, RTT and the remote identity. `FramedSend` and `FramedRecv` wrap
the enums. Only `session.rs`, `stream.rs` and `peet-core` name quinn types (23 uses), so the change
stays contained. The MTU setting stays quinn-only; iroh manages its own.

*Viewer, CLI, MCP.*
- `peet_core::connect` takes a `Target`: a tailnet address, or a broker ID or key. Each attempt
  picks a path. If the saved computer has a tailnet address and Tailscale reports the peer online,
  it uses Tailscale and falls back to the broker when that fails within 3 s. Otherwise it uses the
  broker. Reconnects choose again every time.
- The address box accepts 9 digits with or without spaces. The home list merges tailnet peers with
  paired broker hosts, with online dots from directory lookups.
- First contact by ID shows the host fingerprint. The PIN box becomes a password box for
  `AuthRequired`, and a waiting card covers the accept prompt.
- The session bar names the path: "Tailscale", "Broker · direct" or "Broker · relayed".
- `peet id` prints this device's key and broker ID. `peet connect`, the other CLI commands and the
  MCP `host` argument accept IDs. `--via tailscale|broker` forces a path for testing.

*Work items.*
1. **Spike, go/no-go. Done 2026-11-28: go** (results below). iroh between FUTURA-GPC (home) and DESKTOP-ER4U7GP (office) through a
   relay on futura. Measure punch success, RTT and throughput for 1080p and 4K streams, direct and
   with the relay forced. Settle these questions:
   - Is the home line CGNAT? If so, the broker moves to a VPS.
   - Relay behind Traefik, or on its own port?
   - Does hole punching need QAD?
   - Both machines are on the tailnet, so iroh will find a "direct" path over their 100.x
     addresses unless we filter Tailscale's ranges out of its candidates. Without the filter the
     test proves nothing.
   - Does noq's API fit our transport enums? Does iroh's rustls/ring setup coexist with ours?
   - Building with MSRV 1.91, and the binary size cost.
2. Device keys: an identity module, ACLs, `peet id`, and quinn certificates from the keys in both
   directions. **Done 2026-11-28**, notes below.
3. Transport enums, the host accepting on both endpoints, `Target` in core. **Done
   2026-11-28**, notes below.
4. `peet-broker`: relay with access control, directory, SQLite, Dockerfile, Linux build in CI and
   release. Deploy on futura with DDNS and port forwards. **Done 2026-11-28**, notes below.
5. Host broker client: registration, heartbeat, `[broker]`, tray state and ID. **Done
   2026-11-28**, notes below.
6. Authorisation: `Identity` variants, `paired.toml`, Tailscale pairing, SPAKE2 password with
   lockout, the accept prompt through the pipe and tray, paired-device management. Protocol v3.
   **Done 2026-11-28**, notes below.
7. Viewer, CLI and MCP as above. **Done 2026-11-30**, notes below.
8. Installer page for broker URL and token (both install modes), docs, release 0.5.0.
   **Built 2026-11-30**, notes below; the release itself waits for the merge.

*Exit.* From DESKTOP-ER4U7GP, with the Tailscale path forced off, the viewer reaches FUTURA-GPC by
ID, both direct and with the relay forced, after pairing each of the three ways. A host reached
once over Tailscale then works by ID with no prompt. A wrong host key is refused. The service
worker re-registers after a session switch.

*Risks.* Relayed 4K at 12 Mbit/s eats home upload: fine for one or two sessions on a typical NBN
plan, not for many. CGNAT on the home line rules out port forwarding. iroh is new at 1.x, and its
quinn fork puts two QUIC stacks in every binary.

*Spike results (2026-11-28).* Code in `spikes/iroh` (standalone crate, not a workspace member):
`peet-iroh-spike host` and `view <id>` send a synthetic stream shaped like peet-host's (H.264-sized
frames at a set bitrate, a keyframe every 120, a frame skipped while three are unacknowledged), and
both ends log every change of selected path. Relay: `n0computer/iroh-relay:v1.5.0` on futura in
`/mnt/kingston/dockers/peet-relay-spike`, plain HTTP behind Traefik at
`https://peetconnect.biap.cc`, allow-list of the two spike keys, no QAD. Verdict: **go**.

Network facts:
- The home line is not CGNAT. Public IP 121.200.13.130; ports 80/443 already forward to Traefik,
  and `*.biap.cc` is a wildcard to it. Home NAT is endpoint-independent, and its router does UPnP.
- The office NAT is symmetric (mapping varies by destination). Its router answers UPnP discovery
  but refuses every mapping (`NoPortsAvailable`, `PortInUse`).
- Tailscale gets direct between the two through the home router's UPnP mapping (its peer address
  is the router, 192.168.20.1, because the router masquerades mapped traffic).

Results, office viewer to home host, 60 fps:

| Path | Throughput | Skipped | Frame send→ack p50 / p95 / p99 | RTT |
|---|---|---|---|---|
| Own relay, relay forced | 12 Mbit/s | 0.3% | 11 / 16 / 23 ms | 10 ms |
| Own relay, relay forced | 25 Mbit/s | 0.4% | 13 / 20 / 37 ms | 12 ms |
| Own relay, relay forced | 50 Mbit/s | 2.2% | 16 / 24 / 66 ms | 15 ms |
| Direct, home port mapped by UPnP (direct 37 ms after connect) | 12 Mbit/s | 0.2% | 10 / 17 / 22 ms | 8 ms |
| Same, roles swapped: office host, home viewer mapped (direct after 47 ms) | 12 Mbit/s | 0.4% | 9 / 19 / 32 ms | 8 ms |
| n0's public relays (nearest is US West) | 1.1 Mbit/s, rate-limited | 97% | 1.9 s | 360–800 ms |

What the spike settled:
- **The relay works behind Traefik.** No own port or certificate is needed for relaying. Home
  upload carries 50 Mbit/s relayed, so a relay on futura is fine for a few sessions. n0's relays
  are unusable from Australia, so we never fall back to them.
- **Direct needs one side reachable from outside.** That means a UPnP mapping (or an easy NAT once
  QAD is on) plus an inbound firewall allow rule on that side. Office (symmetric) to home (port
  restricted, unmapped) cannot punch: every probe on both sides was lost.
- **iroh's own port mapper fails on our machines.** It runs the SSDP search from 0.0.0.0, and on a
  Windows machine with several adapters (Hyper-V, Tailscale, WireGuard) the multicast leaves by the
  wrong one: no gateway answers. Searching from the LAN address finds it, and the home router grants
  `AddPortMapping` and `AddAnyPortMapping`. So we map the port ourselves (`igd-next`, search bound
  to the default-route address) and announce it with `Endpoint::add_external_addr`. Turn off
  iroh's `portmapper` feature. Worth an upstream issue too.
- **Bind to the default-route interface, not 0.0.0.0.** On 0.0.0.0 iroh offers every adapter as a
  candidate (Tailscale, the Metroid WireGuard tunnel, Hyper-V) and, between two tailnet machines,
  goes direct over Tailscale. iroh has no candidate filter (`addr_filter` only affects publishing;
  `path_selector` is unstable), but `bind_addr` on the default-route IPv4 works. IPv6 later.
- **Windows Firewall blocks the punched path** until the exe has an inbound UDP allow rule. Neither
  test user is an administrator, so the rule had to be added by hand. The per-machine installer
  must add rules for peet-host.exe and peet-viewer.exe. A per-user install gets the Windows prompt,
  which needs an administrator, and otherwise falls back to the relay.
- **Use the system resolver for the relay host name.** iroh's resolver queries every adapter's DNS
  server. On FUTURA-GPC the WireGuard tunnel's server (192.168.1.1) answers with the public IP,
  which is unreachable from inside because the home router has NAT loopback off, while Windows
  itself picks AdGuard (futura). Plug the OS resolver into `Builder::dns_resolver`.
- **QAD is not needed for the first cut.** With UPnP on one side, the other side's address comes
  from the probes themselves. QAD helps two easy NATs without UPnP. It needs a UDP forward (7842)
  and the relay holding its own certificate, so it waits.
- **Traefik breaks the captive-portal probe.** iroh's `http://<relay>/generate_204` gets
  redirected to HTTPS, so iroh reports a captive portal. Harmless so far; route that path over
  plain HTTP for the real broker.
- **API fit is good.** noq's `Connection`, `SendStream` and `RecvStream` mirror quinn's (`open_bi`,
  `accept_uni`, `read_exact`, `write_all`, `finish`, `closed`). The differences: RTT is per path
  (`conn.paths()`), the peer is `remote_id()`, and `export_keying_material` exists for SPAKE2
  channel binding. iroh 1.5 uses ring and rustls 0.23 like the workspace. Its MSRV is 1.91.
- **Size:** the spike is 14.2 MB with the workspace's release profile (thin LTO, stripped). The
  installed peet-host.exe is 6.9 MB, so expect several MB per binary. Measure for real in item 3,
  with `portmapper` and `metrics` off.
- **The relay's access callback is the broker hook.** `access.http` makes the relay POST each
  connecting endpoint ID to a URL. The directory can answer that, so the relay itself can stay the
  stock image.

*Work item 2 (2026-11-28)*: device keys.
- **Module.** `peet_transport::identity` (re-exported from peet-core), not core: the host
  depends on peet-transport and not on core, and the TLS configs live there. `DeviceKey` is a
  32-byte ed25519 seed (the same seed becomes the iroh secret key in item 3); `PublicKey` prints
  as 64 hex digits like an iroh endpoint ID, with a `fingerprint()` of the first 12 in groups of
  four (`b448 66f9 e59f`).
- **Two keys per machine.** The host key and the client key are separate files, because item 3
  runs an iroh endpoint for each and two endpoints with one ID would fight over the relay. The
  viewer, CLI and MCP share the client key. Still open after item 3 (see there): two
  sessions at once each bind an iroh endpoint with that key.
- **Where.**
  - `client.key`: `%LOCALAPPDATA%\PeetConnect`.
  - Console host: `host.key` in the same folder.
  - Service: `host.key` in `%ProgramData%\PeetConnect`, locked to SYSTEM and Administrators like
    host.toml, both at creation and whenever the service resets the folder.
  - `host.pub` sits beside each host key, readable by users.
  Keys live in local folders, never roaming `%APPDATA%`, so a roaming profile cannot copy one
  identity to two computers.
- **Key files.** A comment line, then the seed in hex. A file that exists but does not parse is an
  error, never a reason to make a new key. Two processes creating the key at once both end up
  with the same one: each writes a temporary file and hard-links it into place, and the loser
  reads the winner's key. A host that cannot load its key runs with a temporary one and logs an
  error. A client in the same position warns.
- **TLS.** Certificates are self-signed Ed25519 certificates from the device keys (rcgen, from a
  PKCS#8 wrapping of the seed). The host asks for a client certificate but does not require
  one. Neither side checks the other's certificate. TLS 1.3's CertificateVerify still proves
  possession of the private key, so `peet_transport::peer_key(&connection)` (the Ed25519 key out of
  the peer's certificate, via rustls-webpki) is a trustworthy identity. No wire protocol change.
- **Surfaces.**
  - `peet_core::SessionInfo::host_key`.
  - The host logs each session's device fingerprint.
  - The control pipe gains `HostStatus.host_key` and `SessionInfo.device_key` (both
    `serde(default)`).
  - `peet id` prints the client key and any local host keys, read from `host.pub`, so it works
    without admin rights for the service.
  - `peet id <host>` prints the key a host presents.
- **Verified on FUTURA-GPC** against its own Tailscale IP, with a new console host on port 7745
  beside the installed 0.4.3 host:
  - first runs created both keys;
  - `peet id <host>` reported the same key as `host.pub`;
  - the host logged the CLI's fingerprint;
  - a 0.4.3 CLI connected to the new host (device `none`);
  - the new CLI connected to the 0.4.3 host ("presents no device key").
  Unit tests cover the RFC 8032 test vector, key file round trips, the malformed-file case,
  certificate key extraction, and both ends learning each other's key over loopback.
- **Not verified:** the service's `%ProgramData%` key and its ACL (no administrator here).

*Work item 3 (2026-11-28)*: one transport over two stacks.
- **`peet_transport::Connection`** is an enum over `quinn::Connection` and iroh's, with
  `SendStream`/`RecvStream` enums inside `FramedSend`/`FramedRecv`. It covers open and accept
  (bi and uni), close, `closed`, `close_reason`, `peer_key` and `path`. `TransportError` no
  longer wraps quinn's error types: `Connection(Closed)` carries our own close reason (`ByPeer`,
  `Locally`, `TimedOut`, `Other`), so callers match one type whichever stack they are on.
  Neither `session.rs`, `stream.rs` nor `peet-core` names quinn any more. Only the host's quinn
  accept loop in `main.rs` does.
- **`peet_transport::broker::BrokerEndpoint`** sets up iroh as the spike prescribed:
  - `presets::Minimal`, our relay or none.
  - One IPv4 socket on the default-route address, found by connecting a UDP socket to 1.1.1.1
    (nothing is sent). It falls back to 0.0.0.0 when that address is a Tailscale one (exit node).
  - A `SystemResolver` (tokio's `lookup_host`) plugged into `dns_resolver`.
  - Our idle timeout and keep-alive on iroh's transport config.
  - `portmapper` and `metrics` features off. UPnP mapping waits for item 5.
  - Dropping a `BrokerEndpoint` spawns `close()`, because iroh logs an error and aborts on a
    plain drop. `finish_closing` lets the CLI wait up to 1 s for those closes before it exits.
- **Path.** `Connection::path()` gives `Quic(addr)`, `Direct(addr)`, `Relay` or `Unknown`, read
  from iroh's selected path. `SessionInfo::path` holds it at handshake time and
  `SessionGuard::path()` the current one. `peet id <host>` prints it.
- **ALPN `peetconnect`**, not `peetconnect/3`: the version travels in the hello on both paths,
  so a mismatch gets the readable `UnsupportedProtocolVersion` instead of a TLS failure.
- **Host.**
  - The iroh listener runs only when host.toml has a `[broker]` table (`url`, `port`, default
    7736) or `--broker-url`/`--broker-port` is given. Default installs open no new port.
  - If it cannot bind, the host logs an error and keeps serving Tailscale.
  - Both listeners hand connections to the same `session::run`.
- **Authorisation until item 6.** `[allow] devices = ["<key>"]` (and `--allow-device`) admits
  a device key on either path. Over Tailscale the tailnet identity is tried first, because it
  names the user and node; a device rule is the fallback (so it also admits a LAN peer over
  plain QUIC). Off the tailnet only device rules apply; anything else gets `NotAuthorised` and a
  tray notice naming the fingerprint. A malformed key or broker URL now stops the host at
  startup, like a TOML error.
- **`peet_core::Target`**: `Tailnet(SocketAddr)` or `Device { key, addrs }`. `resolve` accepts
  `KEY` or `KEY@ip[:port][,ip[:port]]` (port 7736 by default) besides the old forms, so the
  viewer's address box takes a key too. The relay comes from `ConnectOptions::relay`, standing
  in for the broker URL that the client config gets in item 7. The CLI has global `--relay` and
  `--relay-only` for testing. Each session binds its own iroh endpoint, as each quinn session
  binds its own socket. Broker IDs need the directory (items 4 to 7).
- **MSRV 1.91.** Clippy's MSRV-aware `duration_suboptimal_units` then fired on eight
  `Duration::from_secs(n * 60)` constants, now `from_mins`/`from_hours`.
- **Verified on FUTURA-GPC.** A new console host ran on 7745/7746 beside the installed 0.4.3
  host.
  - Without a device rule, `peet id KEY@192.168.20.101:7746` got `NotAuthorised` in a second.
  - With the CLI's key allowed, the CLI ran `id`, `monitors` and a 1920x1080 screenshot over
    `direct 192.168.20.101:7746`. The viewer streamed monitor 0 over iroh (NVIDIA encoder,
    D3D11 decoder at 1080p).
  - The Tailscale path still worked from the new CLI and from the 0.4.3 CLI, and was labelled
    with the tailnet user.
  - A wrong port failed with "timed out".
  - The `relay_probe` example came online at the spike relay in 3.3 s with the allowed spike
    key, and without the `--dns` override the spike needed, which confirms the resolver fix. A
    temporary key was refused.
  - Unit tests: a direct iroh round trip between two endpoints (keys checked both ways), a
    dial with no relay and no address, the quinn loopback test on the enum, `resolve` for keys
    and addresses, and the `[broker]`/`devices` config.
- **Not verified:** a full relayed session (the spike relay admits only the spike's two keys;
  item 4 brings our own relay), and anything across two machines.
- **Open:**
  - Two sessions at once from one machine each bind an iroh endpoint with the client key. That
    is harmless direct, but on the relay the second registration displaces the first. Item 7
    should share one client endpoint per process, and decide what the viewer and MCP running
    together means.
  - The default-route address is read once at bind. A host whose LAN address changes keeps a
    dead socket until it restarts.
  - Binary size roughly doubles. With the release profile, peet-host.exe went from 6.9 MB
    (installed 0.4.3) to 14.4 MB and peet.exe from 6.6 MB to 14.0 MB, even with `portmapper`
    and `metrics` off. Expect about the same for the viewer. Worth trying `opt-level = "s"` for
    the iroh and noq crates before 0.5.0 ships.

*Work item 4 (2026-11-28)*: the broker, deployed.
- **One process, two ports.** iroh-relay's own route table (`Handlers`) takes only synchronous
  handlers on exact paths, and its builder is crate-private, so `/v1` cannot live inside the
  relay's HTTP server. `peet-broker serve` runs the stock relay service (`Server::spawn`,
  plain HTTP on 3340) and an axum app for `/v1` (3341). The reverse proxy sends `/v1` to 3341
  and everything else to 3340, so clients see one URL for both.
- **`crates/peet-broker-api`** holds the wire types, `HostId` (nine digits, shown `123 456 789`,
  parsed with or without spaces or dashes) and request signing. Each request carries `peet-key`,
  `peet-time` and `peet-signature` headers. The signature is Ed25519 (ring) over a context
  string, the method, the path and query, the time and the body's SHA-256. The broker refuses
  a time more than 5 minutes off. The crate depends only on ring and serde, so the broker does
  not link quinn.
- **Routes.**
  - `GET /v1/health` (unsigned).
  - `POST /v1/register`: a new key needs a token. A known key re-registers without one, keeps
    its ID and may rename; changing kind is a 409.
  - `POST /v1/heartbeat`: updates last seen and optionally the name.
  - `GET /v1/hosts/{id}`: registered callers only, so IDs cannot be enumerated from outside.
    It returns key, name, online and last seen. "Online" means connected to the relay now, or
    a heartbeat in the last 90 s.
- **Storage.** SQLite (rusqlite, bundled, WAL) with `devices` and `tokens`. Tokens (`pbt_` and 48
  hex digits) are stored only as their SHA-256 and shown once. Admin subcommands work on the
  file directly, beside the running server: `token create|list|revoke`, `device list|remove`.
  Host IDs are random in 100 000 000 to 999 999 999, retried on a clash.
- **Relay gate.** An `AccessControl` over an in-memory allow-list. It is loaded at start,
  updated on registration and reloaded from the database every 10 s. A device removed by the
  admin command is disconnected from the relay (`Clients::disconnect`). Refused devices retry
  with backoff, so refusals log at debug, and iroh-relay's per-attempt warning is filtered by
  default.
- **Captive-portal probe.** The plan was to let `http://<relay>/generate_204` through Traefik
  over plain HTTP. That cannot be done with labels. The `web` entrypoint's HTTPS redirect is a
  generated router at priority MaxInt64-1, and Traefik caps user routers at MaxInt64-1000 (a
  router above that is disabled with an error). Instead `BrokerEndpoint` turns off iroh's
  `captive_portal_check`. With one relay of our own it adds nothing: behind a real portal the
  relay connection fails anyway.
- **Packaging.** `bins/peet-broker/Dockerfile` (built from the repo root; rust:1-bookworm, then
  debian:bookworm-slim, uid 10001, `/data` volume, 85 MB). There is also a `.dockerignore`, the
  compose file in `bins/peet-broker/deploy/`, and `bins/peet-broker/README.md` for operators.
  - CI: the existing Ubuntu job already builds and tests the workspace, broker included. A new
    `broker-image` job builds the image.
  - Release: a `broker` job pushes `ghcr.io/billpeet/peet-broker:{version,latest}` (no `latest`
    for pre-releases) and attaches `peet-broker-<version>-linux-x64` to the draft. Neither job
    has run yet. The first GHCR push creates a private package; make it public, or log in on
    futura, before deploying from it.
- **Deployed on futura** at `/mnt/kingston/dockers/peet-broker`. `src/` is a copy of the working
  tree; the image `peet-broker:local` is built there, and the data lives in the named volume
  `peet-broker_peet-broker-data`. Traefik serves `https://peetconnect.biap.cc` (Let's Encrypt).
  No new port forwards or DNS records: 443 already forwards to Traefik and `*.biap.cc` is a
  wildcard. QAD (UDP 7842) is not deployed. The spike stack is down (`docker compose down`;
  its folder is still there).
- **Production state.** Token 1, "FUTURA-GPC development (M9)", enrolled FUTURA-GPC's client key
  as a viewer and its console host key as host **535 615 184**. The token itself is recorded
  nowhere; revoke it with `token revoke 1` once it is no longer wanted.
- **Verified.**
  - Locally on FUTURA-GPC, a broker with a fresh database: a registration without a token got
    403; a bad token got 403; a viewer and a host enrolled; the client reached the relay only
    after registering; lookup and heartbeat worked.
  - A full session went through our relay with only the host key (`--relay-only`: `id` and a
    1080p screenshot, `via relayed`). Without `--relay-only` it went direct on the LAN, the
    host's address learnt through the relay.
  - `device remove` disconnected the host from the running relay within the refresh, and later
    connections were refused.
  - Through Traefik on futura: health, a 401 for unsigned lookups, and a temporary key refused
    by the relay.
  - The same relay-only session against `https://peetconnect.biap.cc`: `id` in 1.25 s and a
    screenshot. With the relay allowed it went direct on the LAN. The lookup showed host
    535 615 184 online.
  - Unit tests: signing and tampering, `HostId` text, JSON shapes, the database, the relay
    allow-list, and the whole register, heartbeat and lookup flow through the axum router.
- **Not verified:** the CI and release jobs (they run on push), and a session across two
  machines through the production relay (the item 5 to 7 exit tests).
- **Open:**
  - An endpoint takes 3 s (local relay) to 6 s (futura) to report online after binding. That
    looks like net-report probe timeouts. Dialling does not wait for it, but a host shows
    online that much later after it starts.
  - Closing an iroh endpoint with a relay attached takes about 1 s, so the CLI's
    `finish_closing` now waits up to 3 s.
  - No rate limit on registration attempts.
  - A signed request could be replayed within the 5-minute window by someone who could read
    it, which TLS prevents.
  - Nothing backs up the database yet.

*Work item 5 (2026-11-28)*: the host registers, and says so.
- **Directory client** in `peet_transport::directory`, so the viewer can use it in item 7. It
  uses reqwest, which iroh already links (one version in the tree), with rustls, ring and the
  embedded Mozilla roots that iroh trusts for the relay. Host names resolve through the OS.
  `Directory::{register, heartbeat, host}` sign every request; errors come back as
  `Unreachable` (short: "cannot connect: ..." or "timed out"), `Refused { status, message }`
  (the broker's own words) or `BadResponse`.
- **`[broker]`** gains `token` (`--broker-token`) and `upnp` (default true). The template
  header documents the table. `peet-host --install` writes the broker flags into a new
  host.toml like the others.
- **Order at startup.** The host registers first (at most 5 s), then binds the iroh endpoint.
  The relay admits registered keys only, and an endpoint it refused waits out iroh's backoff
  (up to 16 s) before trying again. When registration succeeds later, the host calls
  `network_change()` to redial the relay at once.
- **Staying registered** (`bins/peet-host/src/broker.rs`). It heartbeats every 30 s. A 403 on a
  heartbeat means an operator removed the device, so the host registers again: with a valid
  token it enrols afresh and gets a **new** ID. To keep a host out, revoke its token too (the
  broker README says so). With no token configured the state is "needs token"; a refusal
  retries every 10 min; an unreachable broker retries at 5 s doubling to 5 min, and a failed
  heartbeat just tries again at the next beat. A refusal clears the ID from the status; an
  unreachable broker keeps it.
- **Relay link.** `BrokerEndpoint::relay_state()` is a watch over iroh's `home_relay_status`:
  disabled, connecting, connected, refused (auth denied) or failed.
- **UPnP.** `BrokerEndpoint::keep_port_mapped` maps the endpoint's port with `igd-next`
  (`aio_tokio`, no default features, over the hyper already in the tree), searching from the
  endpoint's own LAN address as the spike found necessary. It asks for the same external port,
  then any port. A router whose external address is private or CGNAT is skipped. The mapped
  address goes to iroh with `add_external_addr`. Lease 1 h, renewed every 20 min, retried
  every 5 min after a failure (logged once at info). It is removed at shutdown before the
  socket closes.
- **Control pipe.** `HostStatus.broker: Option<BrokerStatus>` (`serde(default)`, so an old
  tray reads a new host and the reverse): URL, local address or bind error, registration
  state, host ID, relay link and mapped address. `BrokerStatus::summary()` makes the
  one-line description the tray shows. `PEETCONNECT_CONTROL_PIPE` overrides the pipe name for
  host and tray, so a development host can run beside an installed one.
- **Tray.** Under the state line: the broker line ("Broker: online, router port mapped",
  "Broker: needs an enrolment token in the configuration", "Broker unreachable: ...") and
  "Copy host ID 535 615 184", which puts the nine digits on the clipboard. The tooltip
  gains an "ID ..." line.
- **Verified on FUTURA-GPC.** A console host (7745/7746, beside the installed 0.4.3 host, own
  pipe name) with `[broker] url = "https://peetconnect.biap.cc"` and no token:
  - It registered in 60 ms as 535 615 184 (the key is already enrolled), mapped
    121.200.13.130:7746 on the home router in 1.3 s, and joined the relay 3 s after start.
    The pipe reported all of it.
  - `peet --relay-only id <key>` reached it through the production relay.
  - A shutdown over the pipe removed the router mapping.
  - Against a local broker with a fresh database: no token gave "needs token" (and an error
    in the log naming the setting). `--broker-token` enrolled it. `device remove` was
    noticed at the next heartbeat and the host enrolled again with a new ID. After
    `token revoke` plus `device remove` the state became refused ("the enrolment token is
    not valid"). Stopping the broker gave "unreachable" at the next heartbeat; it returned
    to registered once the broker was back.
  - Unit tests: the directory client over real HTTP against the broker's router (in
    `peet-broker`), status JSON from older hosts, the summary lines, retry backoff, the
    `[broker]` keys, public-address checks for UPnP.
- **Not verified:**
  - The tray menu itself. The installed tray holds the single-instance mutex, and the summary
    lines are unit-tested.
  - A direct connection from outside through the UPnP mapping. It needs the office machine
    and an inbound firewall rule for the development exe, so it is left for the exit test.
  - The service worker re-registering after a session switch (needs an administrator).
- **Open:**
  - Host IDs change when a removed host enrols again. That is right after a deliberate
    removal, but a paired viewer (item 6) will hold the old ID. Item 7 should look hosts up
    by key as well as by ID.
  - The broker could tell the host apart from other refusals with error codes rather than
    status plus text. Not needed yet.
  - `peet id` does not show the host ID yet (item 7). *Item 6: `peet id <host>` prints the
    broker ID from the hello.*
  - Release peet-host.exe grew from 14.4 MB (item 3) to 17.0 MB. reqwest was in the tree
    but unused until now, so its HTTP client code is new to the binary, and so are igd-next
    and its XML parser. That adds to the `opt-level = "s"` case for 0.5.0.

*Work item 6 (2026-11-28)*: pairing.
- **Protocol v3.** `ServerHello::Accepted` gains `broker_id`. New: `ServerHello::AuthRequired
  { host_name, methods, password }` (methods `Password` and `Accept`; `password` carries the
  Argon2id salt and settings), `ServerHello::Spake`, `ServerHello::SpakeConfirm`, and the viewer's
  `ClientAuth::{Password, Confirm, RequestAccept}`. New reject reasons, appended so the old
  indices hold: `Denied`, `NoOneToAccept`, `NoAnswer`, `PasswordIncorrect`, `PasswordLockedOut`.
  `ClientHello` is unchanged and `Rejected` keeps index 1, so a v2 peer still reads
  `UnsupportedProtocolVersion` (a test pins the bytes).
- **Who a peer is.** `auth::Identity` is `Localhost`, `Tailscale { node, user, tags }` or
  `Device { key, label }`. Over Tailscale the allow-list comes first; then, on either path, a key
  in `[allow] devices` or in `paired.toml`. An unknown key off the tailnet may pair; over
  Tailscale it is still `NotAuthorised`. Order in the handshake: version, paused, identity
  (pairing if needed), PIN, codec. The PIN still applies to every path and every connection.
- **`paired.toml`** beside host.toml (`%ProgramData%` for the service, locked like host.toml and
  re-secured by `machine::secure`). Written whole through a temporary file. Entries: key, label,
  `paired_by` (`tailscale`, `password`, `accept`), `paired_unix`. A file that exists but does not
  parse is never overwritten: pairing then works in memory until the host stops, with an error
  in the log.
- **Tailscale pairing.** While the host has a `[broker]` table, a viewer the tailnet allow-list
  admits is added to `paired.toml` as it connects (labelled `node (user)`), and the hello tells
  it the broker ID. Hosts without `[broker]` record nothing.
- **Password.** `peet-host --set-password` (asked twice without echo at a console, or one line
  of standard input; at least 8 characters) writes `[broker] password = "argon2id$m=..,t=..,p=..
  $salt$secret"` with toml_edit, keeping the file's comments; `--clear-password` removes it;
  `--for-service` edits the `%ProgramData%` file. Argon2id at OWASP's minimum (19 MiB, t=2,
  p=1); a viewer refuses settings above 256 MiB, t=16, p=8. SPAKE2 is RustCrypto `spake2` 0.4
  (the 0.5 line is still pre-release); the identities include both device keys. Key
  confirmation is an HMAC under the SPAKE2 key over a label and 32 bytes of TLS exported keying
  material (`Connection::channel_binding`, both stacks), so the exchange is bound to the one TLS
  session. The viewer checks the host's confirmation too, and refuses an `Accepted` that skips
  it (`ConnectError::HostUnproven`). The stored secret is password-equivalent, which is why it
  lives only in the protected host.toml.
- **Lockout.** Five wrong passwords from one key in a sliding 10 minutes lock that key out;
  twenty from all keys together suspend password pairing for everyone, because new keys cost
  nothing. That second limit lets a stranger block the password for 10 minutes; the accept
  prompt and Tailscale pairing still work then. Each wrong password is a tray notice
  ("wrong password (2 of 5 before a lockout)").
- **Accept prompt.** `[broker] accept_prompt` (default true). Offered only when a control client
  has sent `Request::AnswerAccessRequests` and the input desktop is `Default` (not the lock
  screen or UAC; a console host that cannot open the input desktop counts as locked). One
  request at a time; a second device gets `Busy`. The host sends `Notice::AccessRequest` to
  answering clients only and waits 60 s for `Request::AnswerAccess`; it withdraws the request
  (`AccessRequestEnded`) when the viewer leaves or time runs out. Accept admits the session,
  Always allow pairs the key, Deny refuses it and refuses that key again without asking for
  10 minutes. The tray subscribes only after a status with `accept_prompt` set: a 0.4 host drops
  a client that sends a request it does not know.
- **Tray.** A task dialog on its own thread (Accept / Always allow / Deny as command links, Deny
  the default, a countdown in the footer, topmost). It closes itself when the request ends, and
  closing it by hand is Deny. Task dialogs exist only in Common Controls 6, so `peet-winres`
  gained `embed_with_icons_and_common_controls`, which embeds a manifest; only the tray uses it.
  Menu: "Paired devices (n)" lists how new devices get in, then each device ("Remove office-pc
  (b448 66f9 e59f)", with how it paired); removing asks first, then sends `Request::Unpair`,
  and the host ends that device's sessions. The single-instance mutex now follows
  `PEETCONNECT_CONTROL_PIPE`, so a development tray runs beside the installed one.
- **Control pipe.** `HostStatus` gains `paired`, `password_set` and `accept_prompt`
  (`serde(default)`).
- **Client.** `ConnectOptions` gains `password`, `request_access` and `on_waiting`.
  `ConnectError::AuthRequired { host_name, methods }` when the options give no way in the host
  offers (the viewer asks and reconnects, like the PIN), and `HostUnproven`. `SessionInfo`
  gains `broker_id`. The viewer maps the new reject reasons to sentences and does not retry
  them; its password box and waiting card are item 7. The CLI has global `--password`
  (`PEET_PASSWORD`), `--request-access` and `--key <file>` (a throwaway device key, for testing).
- **Linux build.** `peet-host` named `peet_transport` in `config.rs` since item 3 while depending
  on it only on Windows, which would have failed the Ubuntu CI job. peet-transport and
  peet-control are now ordinary dependencies; `cargo check` of the workspace for Linux (WSL) is
  clean with `-D warnings`.
- **Verified on FUTURA-GPC**, a console host on 7745/7746 with its own pipe, `[allow] users` for
  my tailnet login, the production broker, a password, and a development tray:
  - A fresh key directly over the LAN: no password gave `AuthRequired` ("enter its password");
    a wrong one `PasswordIncorrect`; the right one connected and paired it (`paired_by =
    "password"`), about 0.7 s for the whole debug-build command; the next connection needed
    nothing.
  - Five wrong passwords from one key, then the right one: `PasswordLockedOut`. Another key with
    the right password paired at once.
  - The real client key relay-only before any pairing: `AuthRequired`. Then one `peet id` over
    Tailscale (printed `broker ID 535 615 184`, paired `tailscale`), then relay-only again:
    connected via relayed, no prompt.
  - `--request-access` from a fresh key: the dialog appeared over the running apps with a
    countdown (screenshot taken through the host). Always allow (clicked through UI
    Automation) admitted and paired it. Deny gave `Denied`, and the same key again was refused
    in 144 ms without a dialog. A viewer killed while waiting: the host noticed at the idle
    timeout (about 7 s) and the dialog closed itself.
  - `unpair` over the pipe removed the client key; relay-only got `AuthRequired` again.
  - Unit tests: SPAKE2 both ways, wrong password, a different channel binding, verifier text,
    Argon2id limits; channel bindings equal at both ends on real quinn and iroh connections;
    v2-compatible reject bytes; `paired.toml` round trip and the unreadable-file case; lockout
    per key and overall; the host.toml edit keeping comments; control JSON shapes.
- **Not verified:**
  - The tray menu's Paired devices submenu and its remove confirmation (the request it sends was
    tested over the pipe).
  - The locked-screen rule, and `NoOneToAccept` (both need the screen locked, or a host with no
    password and no tray).
  - Ending a live session on unpair.
  - The service: `--set-password --for-service`, `paired.toml` under `%ProgramData%`, the prompt
    with the worker as SYSTEM and the tray as the user (needs an administrator).
  - Anything across two machines (the item 7 exit test).
- **Open:**
  - Prompt spam. With the port mapped by UPnP anyone can reach the endpoint directly, and new
    keys are free, so a stranger can raise one dialog after another (one at a time, each Deny
    blocking only that key). A global rate limit on prompts, or prompts only for registered
    devices, may be needed. Default `accept_prompt = true` makes this matter.
  - Labels of password and accept pairings are the viewer's own `client_name`; only the
    fingerprint is trustworthy, and the dialog shows it.
  - A denied key is refused for 10 minutes even if it then knows the password.
  - Password and PIN overlap. With a password set, the PIN adds little off the tailnet.
  - Binary size: spake2 0.4 brings curve25519-dalek 4 beside iroh's 5.

*Work item 7 (2026-11-30)*: reaching hosts by ID.
- **`client.toml`** (`peet_core::config`): `[broker] url` and `token`, in
  `%LOCALAPPDATA%\PeetConnect` beside `client.key`, falling back to `%ProgramData%\PeetConnect`
  for a per-machine install (item 8 writes that one). A file that exists but does not parse is an
  error, never skipped. `ConnectOptions::broker` defaults to it; `ConnectOptions::relay` is gone
  (the relay is the broker's URL).
- **Registration.** A viewer registers lazily: the first lookup the broker refuses with 403
  registers the device as a viewer (under the machine's name; the viewer, CLI and MCP share the
  key), with the token from the settings, and tries again. Without a token that fails as
  `ConnectError::NotRegistered`, naming `peet broker --token`.
- **Broker route.** `GET /v1/host-keys/{key}` looks a host up by key (registered callers only,
  like `/v1/hosts/{id}`). It finds a host that enrolled again under a new ID, gives online state
  for hosts saved by tailnet address, and doubles as the registration check before a dial by key.
  Redeployed on futura (the image is built from the working tree as before).
- **Known hosts** (`peet_core::known`, `known_hosts.toml` beside `client.key`): one entry per
  host key with its name, broker ID and broker, and last tailnet address. Written after every
  successful connection by viewer, CLI and MCP alike, re-read before each write so two processes
  do not lose each other's entries; an address or ID that moves to another key is taken from the
  old entry. A broken file is left alone and not used. This is where the plan's "favourite holds
  the host's ID and pinned key" lives: the viewer's favourites stay plain target strings, and the
  known hosts link a tailnet address, an ID and a key to each other.
- **Pinning.** Through the broker the host must present the pinned key: an ID whose directory key
  differs, or a connection presenting another key, is `ConnectError::WrongHost` ("this is not the
  computer you connected to before..."). Over Tailscale the tailnet vouches for the address, so a
  new key there replaces the pin (a reinstalled host). An ID the directory no longer knows is
  looked up by the pinned key, so a re-enrolled host is found under its new ID.
- **Route** (`peet_core::route`). `Target` gains `Id(HostId)`; `resolve` takes nine digits with or
  without spaces or dashes. With `Via::Auto`: if the target has a tailnet address (given, or linked
  in the known hosts) and the broker could also reach it, Tailscale is tried when LocalAPI says the
  peer is online (any non-Tailscale address is simply tried), with 3 s for the QUIC connection
  (`TAILNET_FALLBACK`; the handshake, which may wait a minute for the accept prompt, is not
  limited). Otherwise, or on failure, the broker: a lookup (by ID, or by the pinned key), refusing
  an offline host at once (`ConnectError::Offline`) instead of waiting out the dial, then iroh
  directly and through the relay. Handshake refusals over Tailscale do not fall back. `Via::Tailscale`
  and `Via::Broker` force one path. `ConnectError::is_final` tells the viewer which errors not to
  retry.
- **One endpoint per process.** Broker sessions share one iroh endpoint per key and relay
  (`route::shared_endpoint`, weak references; `EndpointGuard::Iroh` now holds an `Arc`), so the MCP
  server's sessions to several hosts no longer displace each other on the relay. Separate processes
  still do: iroh-relay 1.5 keeps the newest connection for a key active and parks the older one,
  so the older process's relayed (not direct) traffic stops while the newer runs. A CLI command
  run during a relayed viewer session can stall the viewer for its duration.
- **CLI.** Global `--broker URL` (replacing `--relay`), `--via auto|tailscale|broker`,
  `--relay-only` (no longer needs `--relay`). Every host argument and the MCP `host` property take
  IDs and keys. `peet broker [--url U] [--token T] [--clear]` writes the user's client.toml and
  registers (or shows the state). `peet hosts` lists the known hosts with ID, tailnet address,
  fingerprint and the broker's online state. `peet id` prints the running host's broker ID (from
  its control pipe) besides the keys; `peet id <host>` says when it was a first contact.
- **Viewer.**
  - The address box takes IDs (placeholder "Search, or type a tailnet name, IP or nine-digit
    ID"); IDs are stored in one spelling (`535 615 184`), and settings saved under another are
    merged on load.
  - Home: the discovery thread asks the broker every 30 s about every known host. Those answers
    count as peers for online dots (an online match wins over an offline one, so a computer off the
    tailnet but reachable by the broker shows online), matched by ID, key, or tailnet address and
    port. Known hosts the broker knows that no card shows get a card (by ID).
  - A host that does not know this device: back on the home screen with the error, a password box
    (when the host offers passwords) and "Ask to be let in" (when it offers the prompt). A wrong
    password clears the box. While asking, the connecting card reads "Waiting for someone at
    {host} to accept / They have a minute to answer", with Cancel.
  - Session bar: the path in the stats pill ("Tailscale", "Direct", "Broker · direct", "Broker ·
    relayed", updated every second), and on a first contact an amber "New computer · key b448
    66f9 e59f" chip. The tray now shows "Host key b448 66f9 e59f" under the ID so the person there
    can compare.
  - `--password` (`PEET_PASSWORD`) and `--request-access` flags, mirroring the CLI; they made the
    tests possible without sending input to this machine.
  - The session thread waits for dropped endpoints to close before its runtime goes (iroh logged
    "Endpoint dropped without calling close" at every session end), and so does `peet mcp` on exit.
- **Stack.** `connect`'s future grew past the 1 MiB main-thread stack in debug builds of `peet mcp`
  (a stack overflow on the first broker call). The dial and the handshake are boxed now.
- **Verified on FUTURA-GPC**, the console host on 7745/7746 (password set, development tray) and
  the production broker:
  - Viewer, fresh known hosts, `--connect 535615184`: back home with "FUTURA-GPC M9 test does not
    know this device yet (enter its password, or ask someone there to accept)", the password box
    and "Ask to be let in". With `--request-access`: the waiting card; Accept in the tray (UI
    Automation) started the session, "Broker · direct", with the "New computer" chip.
  - CLI: the pinned ID without a password gave the hint; `--password` paired it (1.7 s, direct on
    the LAN); then plain `id` worked (relayed at handshake time). `peet hosts` showed it online.
  - After one `peet id 100.106.202.97:7745` (Tailscale), the ID went over Tailscale in 0.1 s;
    `--via broker` with the tailnet address went direct through iroh; `--via tailscale` with the
    ID went over Tailscale; `--via broker --relay-only` relayed.
  - Tailnet address in the known hosts pointed at a dead port: the ID fell back to the broker,
    4.3 s in all.
  - Pinned key altered: `--via broker` with the ID refused with the wrong-host sentence; the
    tailnet address over the broker got "the broker does not know this computer"; over Tailscale
    the pin moved to the real key. An unused ID: "no computer has ID 123 456 789".
  - MCP with `--via broker`: `peet_monitors` for "535 615 184" and for the tailnet address in one
    server, sharing one endpoint, exited cleanly.
  - Viewer home: the ID card online through the broker, an item 3 card saved by key linked to the
    same host, duplicate spellings merged. A wrong password (`--password`) over the broker came
    back with "wrong password" and an empty, focused password box.
  - Unit tests: client.toml round trip and bad URL, known-hosts linking and moving and the broken
    file, ID parsing, peer matching by ID, key and address with port, ID normalisation, the
    host-key route and directory client.
- **Not verified:**
  - Anything across two machines: the M9 exit test is next, from DESKTOP-ER4U7GP with
    Tailscale forced off.
  - The tray's new key line on screen.
  - Typing into the viewer's password box and clicking "Ask to be let in" (exercised through the
    equivalent flags; the button only sets the flag and connects).
  - A viewer whose device is not registered yet registering with a token (the test key was
    already enrolled).
- **Open:**
  - The fingerprint shows after the first connection, not before it; with a password the PAKE
    already stops an impostor, but with Accept the user only learns afterwards.
  - Relay displacement between processes (above).
  - A broker answer is trusted for "offline" and the dial is skipped; a host that has just started
    can take 3 to 6 s to show online.
  - The viewer reads client.toml at each connection and every 30 s; it has no settings screen for
    the broker yet (item 8's installer writes the file).

*Exit test (2026-11-30)*, from DESKTOP-ER4U7GP (office) to the FUTURA-GPC console host on
7745/7746 (home; password set, development tray, UPnP on, which mapped 121.200.13.130:7746),
through the production broker. Release builds of `peet` and `peet-viewer` in `C:\PeetConnect\m9`
on the office machine. Its new client key (`1980 d0ce 4e6c`) was enrolled with a token made for the
test and revoked straight after; the token is not in its client.toml. The viewer gained `--via` for
this. Every connection below used `--via broker` unless it says Tailscale.
- **Password:** by ID with nothing: "does not know this device yet"; with the password: paired,
  1.3 s, direct to the mapped port, flagged as a first contact. Then no prompt, relayed at
  handshake time; `--relay-only` relayed. A 1920x1080 screenshot (1.4 MB) took 2.6 s and 1.7 s
  relayed.
- **Accept:** unpaired on the host, then `--request-access` from the office printed "Waiting for
  someone at FUTURA-GPC M9 test to accept..."; Always allow in the tray (UI Automation) admitted it
  directly and paired it (`paired_by = "accept"`). Then no prompt, also relay-only.
- **Tailscale:** unpaired, known hosts deleted. One `peet id 100.106.202.97:7745` over Tailscale
  paired it and pinned the key; by ID through the broker it then connected with no prompt and no
  first-contact flag; relay-only too; Auto by ID chose Tailscale.
- **Wrong key:** the office's pinned key altered: refused with the wrong-host sentence.
- **Viewer:** started in the office desktop session (a scheduled task with `/it`, since SSH sessions
  have no desktop), `--connect 535615184 --via broker`: connected relayed, D3D11 decoding 1080p, and
  the session bar read "Broker · direct", 8 ms, a few seconds later.
- **Not met: the service worker registering again after a session switch.** Neither machine's
  user is an administrator, so the service cannot be installed; this joins the M4 and M7 service
  checks that wait for one.

*Work item 8 (2026-11-30)*: installer, docs, release preparation.
- **Installer page** "Reach computers off the tailnet" (after the service page, both modes,
  skipped on `/UPDATE`): broker URL and enrolment token, both optional; the URL must start with
  `https://` or `http://`, and a token needs a URL. Silent: `/BROKERURL=` and `/BROKERTOKEN=`.
  - Host side: per-user, `peet-host --set-broker <url> --broker-token <token>` as the installing
    user (their console host's `%APPDATA%` host.toml). Per-machine with the service: `--install`
    gets `--broker-url`/`--broker-token` when it creates the service's host.toml, otherwise
    `--set-broker --for-service`, before the service starts. Per-machine without the service: the
    installing user's console-host file.
  - Client side: per-user, `peet broker --url --token --no-register` as the installing user;
    per-machine, `peet broker --machine` into `%ProgramData%\PeetConnect\client.toml`.
- **`peet-host --set-broker URL [--broker-token T] [--for-service]`** edits `[broker]` in place
  with toml_edit like `--set-password` (shared `edit_broker`), validating the URL.
- **`peet broker --machine` and `--no-register`.**
- **Machine-wide client settings are trusted only from Administrators.** Testing `--machine`
  unelevated showed that any user can create `%ProgramData%\PeetConnect` (nothing had yet) and
  write a client.toml there that every user's viewer would read: one user could send everyone's
  viewer to a broker of their choosing. `ClientConfig::load` now ignores the machine file (with a
  warning) unless both it and its folder are owned by SYSTEM or Administrators
  (`config::owned_by_administrators`, `GetNamedSecurityInfoW`). `peet broker --machine` refuses,
  and removes what it wrote and an empty folder it made, when that does not hold.
- **Accept prompts are rate limited.** After five prompts in 10 minutes that ended without a yes
  (declined, unanswered, or the viewer left), the host stops offering the prompt until the oldest
  ages out (`auth::UNANSWERED_PROMPTS`). Accepted prompts do not count. A stranger can still
  cost the person five dialogs per 10 minutes; the password stays offered.
- **Docs.** README: the broker in the introduction and layout, a section "Off the tailnet: the
  broker" (setup by installer or by hand, the three ways in, pinning, the CLI), the MCP tool list.
  `bins/peet-broker/README.md`: tokens via the installer or `--set-broker`. PACKAGING.md: the
  broker page. CHANGELOG: the 0.5.0 notes under Unreleased.
- **Verified:** `cargo xtask dist` built the installer (Inno Setup 6.7.3, installed per-user with
  winget for this); the wizard showed the broker page after Tasks (driven with UI Automation,
  cancelled before installing; the installed 0.4.3 was untouched). `--set-broker` on a new file
  (template header plus `[broker]`), a bad URL refused, the edit beside a password (unit test).
  The ownership check: a user's file refused, `%ProgramData%` accepted (unit test);
  `peet broker --machine` unelevated refused and left nothing behind.
- **Not verified:** an actual install with the page filled in, in either mode (it would replace
  this machine's 0.4.3; the per-machine path needs an administrator anyway), and the wizard's URL
  check (its edit boxes are not reachable through UI Automation).
- **Sizes (release, this build):** peet-host 18.2 MB, peet 16.5 MB, peet-viewer 23.6 MB,
  peet-tray 1.4 MB; the installer is 17.7 MB (about 10 MB for 0.4). `opt-level = "s"` for the
  iroh and noq crates was not tried.

Clean-up when M9 lands: remove the `peet-relay-spike` folder on futura (the stack is already down)
and the "PeetConnect iroh spike" firewall rule on FUTURA-GPC. Revoke the development token if it
is no longer wanted.

### M10: Linux on KDE Plasma (2026-12-29)

Host, viewer and tray on Plasma 6 under Wayland, installed with `cargo xtask install-linux`.

**Decisions**

- **KWin's protocols, not the desktop portal.** The portal asks the person at the screen for
  consent, which an unattended host cannot have, and it streams what that person picked. KWin's
  `zkde_screencast`, `fake_input` and `plasma_window_management` (what Plasma's RDP server uses)
  need at most a desktop entry asking for them. The cost: other desktops are not supported, and the
  host says so.
- **Frames are copied through memory.** PipeWire hands over shared-memory frames, swscale converts them to
  NV12, and FFmpeg encodes them (`h264_nvenc`, then `h264_vaapi` on each GPU, then `libx264`).
  Zero-copy DMA-BUF is the obvious next step if the host's CPU use matters.
- **The viewer draws in its own subsurface** below GPUI's window, with its own EGL context, for
  the reason M2 gives on Windows: GPUI has no element for video.
- **A systemd user service**, not a system one. It has the session it shares, but none before
  someone signs in.
- **C shims for PipeWire and FFmpeg** (`cc` and `pkg-config`) instead of the bindgen crates, which
  need libclang and break with each FFmpeg release.

**KWin's habits worth knowing**

- It announces a pointer to programs only while a pointer device exists, so a computer without a
  mouse drops the first click. The host keeps one fake device plugged in.
- It ignores clipboard writes that carry an old input serial, which is what GPUI sends. The viewer
  uses the data-control protocol on a connection of its own.
- A window's stream includes its title bar and its popups.
- Waking real monitors takes them away for about a second. Capture waits for them to come back.
- It resizes a virtual display, such as a headless session's, to the size its viewer prefers, and
  keeps a stream at the size it began with. Capture asks for the display's own size and starts
  again when that changes.
- GPUI 0.2.2 announces its size in device pixels when resized by the program, so on a scaled
  display the frame came out too large. It also puts the old size back on the frame when the
  compositor's first message arrives just after the resize. `resize_viewer` works around both.

**NVIDIA's habits**

- A thread in the driver wakes every ten seconds and uses the encoder the process opened first,
  even if it was closed, which crashes the process when another is open. `peet-codec` opens a tiny
  encoder first and closes it last (`linux/nvenc.rs`). An ignored test reproduces the crash.
- The driver's exit handlers never return while an encoder is open, so the host ends with `_exit`.

**Tested against Windows 11** over Tailscale, each viewer and CLI on the other system's host:
video, pointer, keys, Unicode text and window screenshots both ways; single-window mode with a
Linux viewer on a Windows host; the clipboard with the Windows CLI on a Linux host.

Clipboard sync works both ways with either viewer and between two Linux desktops. Fast full-screen
motion at 60 fps and 12 Mbit/s, one minute in all: Linux to Linux (1600x900) and Linux to Windows
(1920x1080) hold 60 fps with at most 45 ms between pictures. `RUST_LOG=peet_viewer=debug` logs the
frame rate and the longest gap every second. A Windows window to Linux ran at 58 fps because WGC's
minimum interval was exactly 1/60 s, which drops pictures that come a little early; asking for a
tenth less gives 59.6.

**Input takes turns.** Every session injects from its own thread, and the Windows host types only
about 33 characters a second, so `peet type` followed at once by `peet key` came out interleaved.
Buttons, keys, text and focus changes now go in the order they arrived at the host, across all
sessions (`peet-host/src/turns.rs`). Plain pointer moves do not wait. `peet type` still returns
before the host has finished typing.

**Layout changes.** Each session compares the monitor list four times a second
(`peet-host/src/layout.rs`) and sends `MonitorsChanged` once a new layout has held for 0.4 s, or
5 s if a monitor is missing, because displays that wake up drop out for a moment. Monitors keep
their IDs for the session. The host starts a stream again when its monitor moved (on Windows also
when it changed size) and stops it when the monitor is gone; the viewer asks for what it needs
instead. Tested on Linux with a resize, an unplugged display and its return. On Windows only the
unit tests cover it, because the one test PC was in use.

**Later.** Audio, multi-viewer, HEVC/AV1, Android viewer, DMA-BUF capture on Linux, other Wayland
desktops (Hyprland followed in M12).

### M11: Channels, going back, and updates on Linux (2026-12-29)

[PACKAGING.md](PACKAGING.md#updates) describes it. What led there:

- **One updater for every program.** The tray and the service each had a copy of the schedule. Now
  whichever program holds a lock is the updater, and files carry its state and what people ask of
  it. That lets a computer with only a viewer, or on Linux only a host, update too.
- **Something else installs.** Seeing whether the new version works, and undoing it, takes a
  program that is not being replaced. `peet update --apply` is that on both systems.
- **Folders are swapped on Linux**, not a link to the current version changed, because the paths of
  the programs have to stay the same for KWin's sake.
- **A build of FFmpeg comes along** on Linux, built under the LGPL and so without x264.

### M12: Hyprland (2026-12-31)

The same host, viewer and tray on Hyprland 0.57 and later. `peet-wayland` picks the backend by what
the compositor offers.

**Decisions**

- **Protocols other compositors have too, where there are any**: `ext_image_copy_capture_v1` for
  pictures, `zwlr_virtual_pointer_v1` and `zwp_virtual_keyboard_v1` for input. Only the window list,
  focus, sizes and the lock state come from Hyprland's own socket. Sway or niri would need those
  from somewhere, and no more.
- **0.57 is the oldest version, and the host checks.** The capture protocol came in 0.54, but that
  version may still write into a picture it has declared finished; up to 0.56 a rotated display comes
  out unrotated, and capturing a window that changes displays can crash the compositor. From 0.57
  the socket takes commands as Lua.
- **No PipeWire.** The compositor writes into our shared memory. A capture has a connection of its
  own (`peet-wayland/src/copy.rs`), so nothing else waits for it.
- **Two virtual keyboards.** One has the computer's layout and sends keys, one has made-up keymaps
  and types text.

**Hyprland's habits worth knowing**

- **The capture protocol's pointer sessions are not to be used.** They would hand out the pointer's
  image apart from the picture, but it is always empty (`CCursorshareSession::render` wants a cursor
  that is both a theme's and a program's, and there is none). Worse, `sendCursorEvents` follows a
  pointer to the captured window after that window has closed, and the whole desktop crashes. Seen
  in 0.57.2; 0.54 has the same code. So the pointer is painted into the picture and viewers get a
  blank shape, which costs the pointer the latency of the video.
- A virtual keyboard has to send its modifiers itself. A new one gets the configured layout, and
  becomes the current one, which is how the host learns that layout.
- Programs hear of a virtual keyboard's keymap when it first sends something. For X11 ones that is
  too late, so an empty modifiers request goes first. Xwayland also ignored a keymap with only the
  keys for the text; a complete one with those keys replaced works.
- Every program gets the keymap in use, focused or not. One made of the characters to type would
  tell them all which ones a password has, so ASCII is always in it, and others are added.
- Changing the current keyboard does not send programs the new one's modifiers. The host sends them
  before a key that follows text or a pause, or the layout group and Caps Lock would be wrong.
- A window that changes between a picture and the request for the next one is not copied until
  something changes again. Displays are. So the host asks for a window once more after 0.7 s.
- It copies single windows while the screen is locked. The host does not pass them on.
- There are no minimised windows. Windows on another workspace can be captured, but as a
  still: they are not drawn there. Those behind another one of their group count as minimised.

**Tested** on 0.57.2: a laptop with an Intel GPU (1920x1200 at 133 %) for capture, encoding and the
viewer; and in a nested session, with programs on Wayland and X11, for input, text, shortcuts, a
second display that is rotated and scaled, the clipboard, waking displays and the lock screen.

## Known hard parts

- Secure desktop: DXGI duplication must run from a process on the desktop being captured.
  The service launches the helper with the console session token and switches desktops as needed.
- DPI and resolution changes mid-session (DXGI returns ACCESS_LOST; reinit, send new monitor layout).
- Keyboard: send scancodes not VKs where possible; handle layout mismatch and stuck modifiers on focus loss.
- GPUI on Windows: API churn and sparse docs. Pin a version; isolate UI from peet-core.
- GPUI has no surface/texture element on Windows and its window has no redirection bitmap:
  video must go through DirectComposition (see M2). Do not try child HWNDs again.
- DXGI duplication can silently deliver nothing. On the dev box this was probably sleeping
  displays (WGC also drops to ~4 fps then); the host wakes them and keeps them on during a
  session. Still keep the GDI and WGC fallbacks behind the watchdog.
- Hardware MFTs are per-vendor; on multi-GPU machines try each until one accepts the device.
- openh264 ships as a Cisco binary for the patent licence; bundling must follow their terms.
  Decided 2026-11-13: release builds leave it out (off-by-default `peet-codec` feature
  `openh264`, enabled by `peet-bench` only); see PACKAGING.md.

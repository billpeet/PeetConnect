# PeetConnect — Packaging, Releases and Updates

GitHub Actions builds every release: one Windows installer and one Linux download, each with
every program. Installed copies update themselves, on one of two channels.

## Decisions (2026-11-13)

| Question | Decision |
| --- | --- |
| Install scope | **Hybrid.** One installer. By default it installs per-user with no admin, and includes everything except the service. Run as administrator, it installs per-machine into Program Files and can also install the unattended-access service. |
| Installer | **Inno Setup 6**, plus our own updater. Updates are full downloads; there are no delta packages. |
| Applying updates | **Automatic when idle**: download in the background, install silently once nothing is in use, then notify. The tray has a toggle to switch to notify-only. |
| Channels (2026-12-29) | **Stable and Canary.** Stable is what somebody published; Canary is every push to master, published by itself. New installs are on Stable. |
| Linux (2026-12-29) | **A download that installs into `~/.local`** without root, brings its own FFmpeg and updates itself. Packages stay the package manager's. |
| A bad update (2026-12-29) | **The version before comes back** by itself when the new host does not start. |
| Signing | **Unsigned for now, and apply to SignPath Foundation.** Updates are always verified against our own ed25519 signature, whether or not Authenticode signing is in place. |

Velopack was considered. It has a Rust crate, delta updates and a GitHub Releases feed. It was
turned down because it is built around a single app, its per-machine installs prompt UAC on every
update, and it has no service support, so the service would have needed custom handling either way.

## What ships

| File | Role | Size (release, uncompressed) |
| --- | --- | --- |
| `peet-tray.exe` | Notification-area app. In a per-user install it also owns the update check. | 0.8 MB |
| `peet-host.exe` | Host: console mode (started by the tray), service and service worker | 5.9 MB |
| `peet-viewer.exe` | GUI viewer | 12.3 MB |
| `peet.exe` | CLI and MCP server | 5.8 MB |

`peet-bench` stays out of the package. That is about 25 MB on disk and roughly 10 MB as an
installer. Only x64 is built; ARM64 can come later.

Tailscale is a prerequisite and is not bundled. The installer checks for `tailscale.exe` (registry
or PATH) and links to the download page if it is missing.

## Layout on disk

|  | Per-user (default) | Per-machine (admin) |
| --- | --- | --- |
| Program files | `%LOCALAPPDATA%\Programs\PeetConnect` | `%ProgramFiles%\PeetConnect` |
| Host config | `%APPDATA%\PeetConnect\host.toml` (unchanged) | `%ProgramData%\PeetConnect\host.toml` for the service; console hosts keep the per-user file |
| Logs | `%LOCALAPPDATA%\PeetConnect\*.log` (unchanged) | `%ProgramData%\PeetConnect\logs` for the service |
| Updater's files | `%LOCALAPPDATA%\PeetConnect\update*.json`, `updates\` | `%ProgramData%\PeetConnect\update*.json`, `updates\` |
| Uninstall entry | HKCU | HKLM |
| CLI on PATH | user PATH | system PATH |

`%ProgramData%\PeetConnect` gets an explicit ACL: SYSTEM and Administrators have full control,
Users can read. Its `updates` folder is SYSTEM and Administrators only. Otherwise a standard user
could swap the installer between verification and launch, and the service would run it as SYSTEM.

## Installer (Inno Setup)

`packaging/peetconnect.iss`, built by `cargo xtask dist`.

- `PrivilegesRequired=lowest` and `PrivilegesRequiredOverridesAllowed=dialog commandline`. The
  first page asks "Only for me" or "Everyone on this computer", and the second choice elevates.
  `UsePreviousPrivileges=yes` (the default) makes reinstalls and updates reuse the earlier choice.
  The updater passes `/CURRENTUSER` or `/ALLUSERS` explicitly anyway.
- **Tasks:**
  - Start menu shortcuts for PeetConnect (the viewer) and PeetConnect Tray
  - Start the tray at sign-in (HKCU Run, the key the tray's own menu toggle already uses)
  - Add `peet` to PATH
  - Per-machine only: install the unattended-access service. This adds a page for the first
    allowed user (pre-filled from `tailscale status --json`) and an optional PIN, and writes
    `%ProgramData%\PeetConnect\host.toml`.
- **Broker page (0.5):** "Reach computers off the tailnet", in both modes and skipped on
  updates: the broker URL and an enrolment token, both optional. Per-user, it runs
  `peet-host --set-broker` and `peet broker --no-register` as the installing user, which edit
  `%APPDATA%\PeetConnect\host.toml` and `%LOCALAPPDATA%\PeetConnect\client.toml`. Per-machine,
  the host side goes into the service's `%ProgramData%` host.toml (through `--install` flags for a
  new file, `--set-broker --for-service` otherwise) or, without the service, the installing
  user's console-host file; the client side goes into `%ProgramData%\PeetConnect\client.toml`
  (`peet broker --machine`), which every user's viewer falls back to. That file is readable by
  all users, token included: an enrolment token only lets a device register. Silent installs
  take `/BROKERURL=` and `/BROKERTOKEN=`.
- **Running processes:** the installer posts `WM_CLOSE` to the tray (which stops the console host
  it started) and stops the service before copying files; Restart Manager
  (`CloseApplications=force`) closes anything else, such as an open viewer. Afterwards it
  starts the service again and relaunches the tray if it had been running, if an update closed it.
- **Uninstall:** stops the tray and host, removes the service, the PATH entry and the Run key.
  Configuration and logs stay unless the user ticks "Remove my settings".
- **Silent switches for the updater:** `/VERYSILENT /SUPPRESSMSGBOXES /NORESTART /CURRENTUSER|/ALLUSERS /UPDATE`.
  `/UPDATE` is our own flag. It skips the task pages and keeps the existing task choices.
- **Both scopes on one machine:** the per-machine install refuses to run while a per-user install
  exists, and offers to uninstall it first, so the tray never ends up with two hosts fighting over
  port 7735.

`scripts/install-service.ps1` stays for development only. The installer calls
`peet-host service install` directly.

## Updates

### Channels

| | Stable | Canary |
| --- | --- | --- |
| What | releases published by hand | every push to master, once CI passes |
| Version | `0.6.0` | `0.6.1-canary.<CI run>`: before the next release, after every other version |
| Release on GitHub | `v0.6.0`, a draft until published | `canary-v0.6.1-canary.12`, a pre-release; the newest 10 are kept |
| Manifest | `releases/latest/download/latest.json` | `releases/download/canary/latest.json`, on a fixed pre-release that CI points at the newest build |

The channel is chosen per computer: in the tray's menu, in the viewer's updates, or with
`peet update --channel canary`. Until someone chooses, a computer is on the channel of the version
it has. Versions only go up, except that a canary set back to Stable may go down to the release it
was built on (`0.6.1-canary.12` to `0.6.0`). If that is not published yet, it waits for the next.

Host and viewer have to speak the same protocol version. When a canary changes it, computers on
Stable cannot connect to computers on Canary until the release.

### Release manifest

Every release has `latest.json` and `latest.json.sig`:

```json
{
  "version": "0.6.0",
  "channel": "stable",
  "published": "2027-01-20T03:00:00Z",
  "notes": "https://github.com/billpeet/PeetConnect/releases/tag/v0.6.0",
  "installer": { "url": "…/PeetConnect-0.6.0-setup.exe", "sha256": "…", "size": 10485760 },
  "linux": { "url": "…/PeetConnect-0.6.0-linux-x64.tar.gz", "sha256": "…", "size": 41943040 }
}
```

- `installer` is the Windows installer. Versions up to 0.5.0 read only that, so they can update
  to anything newer.
- `latest.json.sig` is an ed25519 signature over the exact bytes of `latest.json`. The public key
  (`packaging/update-key.pub`) is compiled into the programs. The private key is the Actions secret
  `UPDATE_SIGNING_KEY`, with an offline backup.
- A manifest counts only if its signature verifies, it is for the channel that was asked, and
  its version is newer. The package must then match `sha256` and `size`.

### Who does it

Any program that may be the only one running on a computer can be the updater: the tray and the
viewer, and on Linux the host. The one that holds a lock file is. In a copy for everyone on a
Windows computer it is the service. The updater:

- checks two minutes after it starts and then every six hours or so. On a metered connection it
  only says that there is something;
- downloads, verifies, and keeps the download across restarts;
- installs once nothing is in use, unless "Install updates automatically" is off. Then "Install
  now" in the tray or the viewer does it.

The other programs read its report and leave requests for it in files, so they show the same
wherever it runs (`crates/peet-update/src/store.rs` lists the files).

In a copy for everyone those files are writable only for administrators, so changing a setting or
"Install now" shows a UAC prompt; the service then does the work. Until someone chooses in PeetConnect,
automatic installs follow `[update] automatic` in the service's host.toml. Without the service
nothing updates by itself, but "Install now" and an administrator's `peet update` work. The download and
everything else that gets run is in `updates` in the program's own folder, not in `%ProgramData%`,
where any user could have made the folder first.

`peet update` checks and installs at once, whatever is in use. `--check` only reports, and
`--channel` and `--automatic on|off` change the settings.

"In use" means that a viewer is connected to the host. On Windows it also means that a
`peet-viewer.exe` or `peet.exe` of ours runs, because the installer has to close those; a `peet mcp`
started by an agent counts. The updater looks again every 10 minutes, and after three days the
tray says what is in the way. A viewer that was the only thing in the way installs the update as
it closes.

### Installing, and going back

`crates/peet-update/src/apply.rs` runs as `peet update --apply`, outside the programs it replaces.

| | Windows | Linux |
| --- | --- | --- |
| Before | copies the four programs to `updates\previous` | unpacks the download beside the version in use and runs each program with `--version` |
| Installs | runs the installer, which closes and restarts tray, host and service | swaps the two folders, restarts the host's service; a running tray sees that and starts over |
| Goes back | stops everything, copies the programs back, starts them again | swaps the folders back, restarts the service and tray |

It goes back when a program does not start or report the new version, or when a host that ran
before is not there with the new version within 90 seconds, or not still there ten seconds later.
A version that did not work is not tried again by itself on that computer; the next one is. If
installing itself fails (a full disk, say), it is tried again after six hours, three times in all.

From before the first change until the outcome is known there is an `unfinished.json`. If the power
goes in between, the next tray, viewer or host to start has the update finished: checked, or undone.
If none of them starts any more, install the download or run the installer again.

The log is `apply.log` in the `updates` folder.

What it cannot see: a host that runs but does not stream. That needs someone to connect.

## Linux download

`cargo xtask dist` in the container of `packaging/linux/Containerfile` makes
`PeetConnect-<version>-linux-x64.tar.gz`. It is built on Debian 12, for glibc 2.36 and later.
`install.sh` in it runs `peet setup`:

```
~/.local/opt/peetconnect/app/        the version in use: bin, lib, share, VERSION
~/.local/opt/peetconnect/previous/   the one before it
~/.local/bin/peet…                   links into app/bin
~/.local/share/applications, icons   menu entries, with the paths in app/bin
```

The paths of the programs never change, because earlier Plasma 6 releases match a program to its
menu entry by path before they let it capture the screen. `peet setup --remove` removes it all.
Programs of the same name that were in `~/.local/bin` before are kept as `peet.old1` and so on, and an
update leaves alone what somebody put there since.

FFmpeg is in `lib/`, because its major version differs between distributions. It is built by
`packaging/linux/build-ffmpeg.sh` under the LGPL with only what PeetConnect uses, and its source is
attached to every release. It has no software encoder: x264 is GPL, and openh264 built from source
has no patent licence (see below). So sharing a computer from the download takes a graphics card
that encodes H.264. A build against a distribution's FFmpeg also uses that one's x264.

## Versioning and releases

- One version for the whole workspace (`[workspace.package] version`), embedded in every program
  (`--version`) and in `HostStatus`.
- **Canary:** push to master. `release.yml` gives the checkout its version
  (`cargo xtask canary-version`), which is never committed.
- **Stable:** `cargo xtask release 0.6.0` changes the version, moves the CHANGELOG's "Unreleased"
  under it, commits, and makes the tag `v0.6.0`. Pushing is left to you. CI makes a draft
  release; look at it and publish it. That is the moment updates go out.
- Write CHANGELOG lines under "Unreleased" as you go. The viewer shows them after an update
  ("What's new"); on Canary that includes "Unreleased".

`.github/workflows/release.yml` runs all of `ci.yml` first. Then it builds and tests the installer
and zip on Windows and the download on Linux, signs one manifest, attests the builds'
provenance, and publishes. For a stable tag it also builds the broker's image.

`scripts/test-installer.ps1` (install, update, a bad update, half an update, uninstall) and
`scripts/test-linux-download.sh` (install on a bare Debian, run, remove) run on every pull request.

To try the updater against a local server, build with the public key of a key pair of your own in
`PEETCONNECT_TEST_UPDATE_KEY`, make a manifest with `cargo xtask manifest --base-url <url>` and the
private key in `UPDATE_SIGNING_KEY`, and run with `PEETCONNECT_UPDATE_MANIFEST=<url>/latest.json`.
A `{channel}` in it becomes the channel's name.

## Code signing

Releases ship unsigned until SignPath approves the project. Users then see SmartScreen's "Windows
protected your PC" and have to click "More info → Run anyway". Updates are not affected, because
they come through our own signed manifest.

What SignPath Foundation expects: an OSI licence (MIT ✓), a public repository, builds on GitHub-hosted
runners, 2FA, and a code signing policy section in the README with their attribution line. Each
release needs a manual approval in their dashboard, which fits the draft-release gate. The
certificate's publisher reads "SignPath Foundation", not your name. If they decline, the fallback
is an OV certificate with cloud signing (SSL.com eSigner or Certum), roughly A$300–600 a year.

## Linux from source, and packages

`cargo xtask install-linux` (`xtask/src/linux.rs`) installs the four programs, three desktop
entries and the icons under `~/.local`, or under `--prefix`; `--destdir` stages them for a
package. `packaging/linux/PKGBUILD` is such a package for Arch, built from the checkout.

- The desktop entries carry permissions: earlier Plasma 6 releases match a program to an entry by
  the path in `Exec` and grant the interfaces in `X-KDE-Wayland-Interfaces`. Each install writes the
  entry with its own path, so do not move the binaries afterwards. KWin 6.8.4 does not check (seen
  by running an uninstalled host, and its files no longer contain the key), so the entries are
  untested on a Plasma that does.
- The host's service is the user's own (`~/.config/systemd/user/peetconnect-host.service`),
  written by `peet-host --install`. A system service would have no desktop to share.
- These copies do not update themselves; the package manager or another `install-linux` does. For
  one that does, see "Linux download".

## Risks and open questions

- **H.264 licensing (decided 2026-11-13):** releases use only Media Foundation encoders and
  decoders, licensed with Windows and the GPU drivers. openh264, compiled from source and so not
  covered by Cisco's patent licence (which covers only Cisco's prebuilt binary), is behind the
  off-by-default `peet-codec` feature `openh264`, which only `peet-bench` enables. The host never
  used it (it creates Media Foundation encoders directly), so earlier builds did not contain it
  either. Windows N editions need the Media Feature Pack, as the host's error says. On
  Linux a build from source uses the distribution's own FFmpeg. The download brings an LGPL FFmpeg
  that encodes only through the graphics card's driver and has no software H.264 encoder; it does
  have FFmpeg's own H.264 decoder, for viewers without hardware decoding.
- **Antivirus:** remote-access tools are often flagged as potentially unwanted ("RemoteAdmin"),
  and unsigned ones more so. Submit each release to Microsoft's false-positive portal until
  signing is in place.
- **Agents holding `peet.exe`:** the idle rule above defers updates while an MCP server runs. If
  that turns out to block updates for days in practice, the alternative is to have `peet mcp`
  exit cleanly when it sees a newer installed version, but most MCP clients do not restart
  servers on their own.
- **Something of ours has to run.** A computer where neither tray, viewer nor (on Linux) host
  ever runs only updates through `peet update`.

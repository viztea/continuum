# Continuum

Low-latency remote desktop for your local network. View from a Mac or a
Linux PC; host on Linux or macOS.

> [!WARNING]
> Most of this code was written with an LLM (Claude), directed and tested
> by a human. It hasn't had an independent security review. Use it on
> networks you trust.

No accounts, cloud services or relays. Hosts advertise themselves over
mDNS, peers authenticate with pinned keys, and video goes over encrypted
UDP with forward error correction (FEC).

| | Viewer | Host |
|---|---|---|
| **Linux** (Wayland) | Linux app (KDE Plasma) | KDE Plasma, GNOME |
| **macOS** 14+ | Mac app | Mac app or CLI |
| **Windows** | | planned |

<p align="center">
  <img src="docs/images/linux-app.png" width="420" alt="The Linux app listing hosts on the network and recent connections">
</p>

## Features

- **Latency.** In full screen, frames hit the display ~2 ms (Linux) or
  ~8 ms (Mac) after decode. On NVIDIA hosts, capture to encode is zero-copy
  on the GPU (~2.5 ms per 1440p frame).
- **Image quality.** Once a region goes static, the host re-encodes it at
  higher quality, then sends lossless tiles with its exact pixels.
- **Loss recovery.** FEC repairs most packet loss, NVIDIA hosts recover
  without a keyframe, and the bitrate adapts to the link.
- **One app.** The same app views and hosts on both platforms. It lives in
  the menu bar or tray and can start at login.
- **Virtual displays (KDE).** The host can create a display sized to the
  viewer's window, even with its monitors off.
- **Screenshots and recording (Mac).** Capture the stream or a region to a
  file or the clipboard. Screenshots wait for lossless tiles, so text is
  pixel-exact. Recordings are HEVC with host audio, and can draw in the
  cursor, clicks and keystrokes.
- Audio, bidirectional clipboard (text and images), multiple displays, and
  pointer lock for games.

## Getting started

### Linux

On Arch, build the package from the latest commit:

```sh
cd packaging/arch && makepkg -si
```

It installs `continuum` and `continuum-host` with their launcher entries,
including the one KWin needs before the host can capture the screen.

To build it yourself, you need Rust, FFmpeg 7+ (with VAAPI and/or NVENC),
PipeWire, libopus, a Vulkan driver and `glslc`. Hosting requires KDE
Plasma 6.1+ or GNOME 45+.

```sh
cargo build --release -p continuum-desktop-linux -p continuum-host
target/release/continuum
```

Run `target/release/continuum --install-desktop-file` to add it to the
application launcher. To accept connections, enable **Settings → Hosting →
Allow connections to this PC**.

### macOS

Requires the Xcode command-line tools, Rust, and `brew install ffmpeg opus`.

```sh
continuum-desktop-macos/build.sh
open continuum-desktop-macos/Continuum.app
```

To host, enable **Settings → Sharing → Allow connections to this Mac** and
grant the two permissions it lists. To keep them across rebuilds, see
[signing](docs/GUIDE.md#signing-the-mac-app).

### Pairing

Hosts only accept paired viewers. On the host, enable **Accept new
viewers** (in Settings → Hosting on Linux, Settings → Sharing on a Mac, or
from the menu bar or tray item), then
connect from the viewer. Pairing mode turns off once that viewer
disconnects.

### Command-line host

```sh
cargo build --release -p continuum-host
target/release/continuum-host --pair
```

`--pair` accepts and remembers new viewers; drop it once yours are paired.
On Linux, `--install-service` installs the host as a systemd user service.
See the [guide](docs/GUIDE.md#hosting) for host options, the KDE virtual
display and hosting on a Mac.

## While streaming

The Mac app puts a stream's controls in the window's toolbar (View →
Customize Toolbar… rearranges them) and its commands in the File, View and
Connection menus. In full screen, and on Linux, move the pointer to the top
edge to show the controls.

On the Mac, keyboard input goes to the host once you click the stream, and
back to the Mac once you click the toolbar.

These shortcuts are handled locally and never reach the host:

| Mac | Linux | Action |
|---|---|---|
| ⌃⌥⌘F | Ctrl+Alt+Shift+F | Full screen |
| ⌃⌥⌘1…9 | Ctrl+Alt+Shift+1…9 | Switch display |
| ⌃⌥⌘M | Ctrl+Alt+Shift+M | Show controls |
| ⌃⌥⌘S | Ctrl+Alt+Shift+S | Stats (latency, bitrate, loss); Connection Info on the Mac |
| ⌃⌥⌘L | Ctrl+Alt+Shift+L | Pointer lock |
| ⌃⌥⌘A | Ctrl+Alt+Shift+A | Mute host audio |
| ⌃⌥⌘C | Ctrl+Alt+Shift+C | Clipboard sync |
| ⌃⌥⌘0 | Ctrl+Alt+Shift+0 | Reset the host's desktop zoom |
| ⌃⌥⌘D | Ctrl+Alt+Shift+D | Disconnect |

Mac only:

| Shortcut | Action | With ⇧ |
|---|---|---|
| ⌃⌥⌘P | Screenshot to a file | to the clipboard |
| ⌃⌥⌘R | Screenshot a region to the clipboard | to a file |
| ⌃⌥⌘V | Start or stop recording to a file | to the clipboard |
| ⌃⌥⌘B | Record a region to a file | to the clipboard |

Full screen has the lowest latency: the compositor passes a full-screen
window straight through, so frames show a refresh or more sooner.

## Troubleshooting

| Symptom | Fix |
|---|---|
| Viewer says "… isn't paired yet" | [Pair](#pairing) it with the host |
| Can't see or control a Mac host | Grant Screen Recording or Accessibility; Settings → Sharing shows which is missing |
| Host doesn't start | Open **Host Log** from the menu bar or tray item |

More in the [guide](docs/GUIDE.md#troubleshooting).

## Docs

| | |
|---|---|
| [User guide](docs/GUIDE.md) | The apps in detail, hosting, host options, performance |
| [Development](docs/DEVELOPMENT.md) | Repository layout, tests, test tools |
| [Architecture](docs/ARCHITECTURE.md) | The design and the measurements behind it |

Licensed under MPL 2.0 (declared in `Cargo.toml`; no `LICENSE` file yet).

# Continuum

A local-first remote desktop built for very low latency. Use the computer
next to you, or across the house, from your Mac or Linux PC as if you were
sitting at it.

There are no accounts, cloud services or relays. Hosts announce themselves
on your network, each side recognises the other by a pinned key, and video
travels over an encrypted UDP transport with forward error correction.

| | View from | Host |
|---|---|---|
| **Linux** (Wayland) | the Linux app (KDE Plasma) | KDE Plasma, GNOME |
| **macOS** 14+ | the Mac app | the Mac app, or the command line |
| Windows | | planned |

## Highlights

- **Fast.** In full screen, frames reach the display about 2 ms (Linux) or
  8 ms (Mac) after they're decoded. On an NVIDIA host, frames go from
  capture to the encoder without leaving the GPU (about 2.5 ms per 1440p
  frame).
- **Sharp.** Once the screen settles, changed areas are re-encoded at higher
  quality, then replaced by their exact pixels.
- **Resilient.** Forward error correction repairs most losses, the stream
  recovers without waiting for a keyframe (NVIDIA), and the bitrate adapts
  to the network.
- **One app to view and host,** on the Mac and on Linux. It runs in the
  menu bar or the tray, and can start at login.
- **Virtual display (KDE).** Stream a display sized to your window, even
  with the PC's monitors off.
- Audio, two-way clipboard (text and images), multiple displays, pointer
  lock for games.

## Getting started

### Linux

You need Rust, FFmpeg 7 or later (with VAAPI and/or NVENC), PipeWire,
libopus, a Vulkan driver and `glslc`. Hosting needs KDE Plasma 6.1+ or
GNOME 45+.

```sh
cargo build --release -p continuum-linux -p continuum-host
target/release/continuum
```

`target/release/continuum --install-desktop-file` adds it to the
application launcher. To let other computers stream this one, turn on
**Settings → Hosting → Allow connections to this PC**.

### macOS

You need the Xcode command-line tools, Rust, and `brew install ffmpeg opus`.

```sh
apps/macos/build.sh
open apps/macos/Continuum.app
```

To host, turn on **Settings → Hosting → Allow connections to this Mac**
and grant the two permissions it lists. To keep them across rebuilds, see
[signing](docs/GUIDE.md#signing-the-mac-app).

### Pairing

A host only accepts viewers it has paired with. On the host, turn on
**Accept new viewers** (in Settings → Hosting, the menu bar item or the
tray item), then connect from the viewer. It turns itself off again once
that viewer disconnects.

### Command-line host

```sh
cargo build --release -p continuum-host
target/release/continuum-host --pair
```

`--pair` remembers each new viewer; drop it once yours are paired. On
Linux, `--install-service` keeps the host running as a systemd user
service. The [guide](docs/GUIDE.md#hosting) covers the options, the KDE
virtual display and hosting on a Mac.

## While streaming

Move the pointer to the top edge of a stream window for its controls. The
shortcuts stay on the viewer:

| Mac | Linux | |
|---|---|---|
| ⌃⌥⌘F | Ctrl+Alt+Shift+F | Full screen |
| ⌃⌥⌘1–9 | Ctrl+Alt+Shift+1–9 | Switch display |
| ⌃⌥⌘M | Ctrl+Alt+Shift+M | Show controls |
| ⌃⌥⌘S | Ctrl+Alt+Shift+S | Stats (latency, bitrate, loss) |
| ⌃⌥⌘L | Ctrl+Alt+Shift+L | Pointer lock |
| ⌃⌥⌘A | Ctrl+Alt+Shift+A | Mute host audio |
| ⌃⌥⌘C | Ctrl+Alt+Shift+C | Clipboard sync |
| ⌃⌥⌘0 | Ctrl+Alt+Shift+0 | Reset the host's desktop zoom |
| ⌃⌥⌘D | Ctrl+Alt+Shift+D | Disconnect |

**Full screen is fastest:** the desktop doesn't composite the window, so
frames show up to a refresh or more sooner than in a window.

## Troubleshooting

- **"… isn't paired yet":** see [Pairing](#pairing).
- **A Mac host can't be seen or controlled:** it's missing Screen Recording
  or Accessibility. Settings → Hosting shows which.
- **The host doesn't start:** open Host Log from the menu bar or tray item.

More in the [guide](docs/GUIDE.md#troubleshooting).

## More

- [User guide](docs/GUIDE.md): the apps in detail, hosting, host options,
  performance.
- [Development](docs/DEVELOPMENT.md): layout, tests, test tools.
- [Architecture](docs/ARCHITECTURE.md): the design, and the measurements
  behind each decision.

Licensed under the MPL 2.0 (declared in `Cargo.toml`; there's no LICENSE
file yet).

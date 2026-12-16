# Continuum

A low-latency remote desktop for computers on your local network, viewed
from a Mac or a Linux PC.

It doesn't use accounts, cloud services or relays. Hosts announce
themselves on the network, each side checks the other against a pinned
key, and video goes over encrypted UDP with forward error correction.

| | View from | Host |
|---|---|---|
| **Linux** (Wayland) | the Linux app (KDE Plasma) | KDE Plasma, GNOME |
| **macOS** 14+ | the Mac app | the Mac app, or the command line |
| Windows | | planned |

## Features

- In full screen, frames are on the display about 2 ms (Linux) or 8 ms
  (Mac) after the viewer decodes them. On an NVIDIA host, frames stay on the GPU
  from capture to the encoder (about 2.5 ms per 1440p frame).
- Once part of the screen stops changing, the host re-encodes it at
  higher quality, then sends its exact pixels.
- Forward error correction repairs most packet loss, the stream recovers
  without a keyframe (NVIDIA), and the host adjusts the bitrate to the
  network.
- The same app views and hosts, on the Mac and on Linux. It runs in the
  menu bar or the tray and can start at login.
- On KDE, a virtual display sized to the viewer's window, even with the
  PC's monitors off.
- The Mac app takes screenshots and recordings of the stream or a region,
  to a file or the clipboard. Screenshots use exact pixels from the host.
  Recordings include host audio, and can show the cursor, clicks and keys
  pressed.
- Audio, two-way clipboard (text and images), multiple displays, and
  pointer lock for games.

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

On the Mac, a stream window's controls are in its toolbar; in full screen,
and on Linux, move the pointer to the top edge for them. On the Mac, keys
go to the host after you click the stream, and stay on the Mac after you
click the toolbar. The viewer handles these shortcuts and doesn't send
them to the host:

| Mac | Linux | |
|---|---|---|
| ⌃⌥⌘F | Ctrl+Alt+Shift+F | Full screen |
| ⌃⌥⌘1 to 9 | Ctrl+Alt+Shift+1 to 9 | Switch display |
| ⌃⌥⌘M | Ctrl+Alt+Shift+M | Show controls |
| ⌃⌥⌘S | Ctrl+Alt+Shift+S | Stats (latency, bitrate, loss) |
| ⌃⌥⌘L | Ctrl+Alt+Shift+L | Pointer lock |
| ⌃⌥⌘A | Ctrl+Alt+Shift+A | Mute host audio |
| ⌃⌥⌘C | Ctrl+Alt+Shift+C | Clipboard sync |
| ⌃⌥⌘0 | Ctrl+Alt+Shift+0 | Reset the host's desktop zoom |
| ⌃⌥⌘P | | Screenshot to a file, or with ⇧ to the clipboard |
| ⌃⌥⌘R | | Screenshot of a region to the clipboard, or with ⇧ to a file |
| ⌃⌥⌘V | | Start recording to a file, or with ⇧ to the clipboard. Press again to stop |
| ⌃⌥⌘B | | Start recording a region to a file, or with ⇧ to the clipboard |
| ⌃⌥⌘D | Ctrl+Alt+Shift+D | Disconnect |

Full screen has the lowest latency. The desktop doesn't composite a full
screen window, so frames show a refresh or more sooner than in a window.

## Troubleshooting

- If the viewer says "… isn't paired yet", pair it with the host first
  (see [Pairing](#pairing)).
- If you can't see or control a Mac host, it's missing the Screen
  Recording or Accessibility permission. Settings → Hosting shows which.
- If the host doesn't start, open Host Log from the menu bar or tray item.

The [guide](docs/GUIDE.md#troubleshooting) has more.

## More

- The [user guide](docs/GUIDE.md) covers the apps in detail, hosting,
  host options and performance.
- [Development](docs/DEVELOPMENT.md) covers the repository layout, tests
  and test tools.
- [Architecture](docs/ARCHITECTURE.md) describes the design and the
  measurements behind it.

Licensed under the MPL 2.0 (declared in `Cargo.toml`; there's no LICENSE
file yet).

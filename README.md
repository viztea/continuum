# Continuum

Continuum is a local-first remote desktop built for very low latency. You
use the computer next to you, or across the house, from your Mac as if you
were sitting at it.

There are no accounts, cloud services or relay servers. Hosts announce
themselves on your network, and viewer and host recognise each other by
pinned keys. Video travels over a custom encrypted UDP transport with
forward error correction. Every stage is tuned, from zero-copy GPU capture
to how the Mac presents frames, and latency is measured, not assumed.

| | Status |
|---|---|
| **Host: Linux (Wayland)** | Working. KDE Plasma and GNOME through the desktop portal; NVIDIA via direct NVENC, AMD/Intel via VAAPI |
| **Viewer: macOS** | Working. Native AppKit/Metal app, macOS 14+ |
| **Host: macOS** | Working. Built into the Mac app (Settings → Hosting) or as a CLI: ScreenCaptureKit capture, VideoToolbox HEVC, CGEvent input, macOS 14+ (tested on an M5 with macOS 27) |
| Host: Windows | Planned |

## Highlights

- **Zero-copy capture and encode on NVIDIA.** Captured frames go from PipeWire
  DMA-BUFs through Vulkan into CUDA and straight to NVENC, driven directly
  rather than through FFmpeg. Encoding takes about 2.5 ms per 1440p frame on
  an RTX 3060.
- **Recovery without keyframes.** Reed-Solomon FEC repairs most losses.
  When a frame is lost anyway, the encoder stops referencing it
  (reference-frame invalidation) and the stream carries on from the last
  good frame.
- **Sharp text.** Once the screen settles, the areas that changed get
  re-encoded at higher quality (static refinement), then replaced by their
  exact pixels as lossless tiles drawn over the video. Optional HEVC 4:4:4
  keeps coloured text crisp while it moves.
- **Adaptive bitrate** driven by loss and queueing delay, with a gentler
  mode for flaky Wi-Fi.
- **Even frame pacing.** The encoder's rate control follows the source's
  real frame rate and stops at the viewer's refresh, and each frame goes out
  in one burst.
- **Virtual display (KDE).** The host can stream a display that matches your
  viewer window's size and refresh rate, and keeps working while the PC's
  monitors are off.
- **Also:**
  - Host audio (Opus).
  - Two-way clipboard for text and images.
  - The host cursor drawn locally on the Mac, so the pointer never waits
    for the network.
  - libei input on Wayland.
  - Multiple displays you can switch between.
- **One Mac app to view and host.** Turn on hosting and other Macs can
  stream this one; it runs in the background with a menu bar item.
- **A Mac app that feels native:**
  - A small main window listing hosts on your network and recent ones, in
    Liquid Glass.
  - Each stream in its own window, with edge-to-edge full screen.
  - Searchable settings.
  - Pointer lock, and system shortcuts sent to the host.

## How it works

```
 HOST (Linux/Wayland)                                VIEWER (macOS)
 ┌───────────────────────────────┐                   ┌───────────────────────────────┐
 │ xdg-desktop-portal + PipeWire │                   │ Swift app (AppKit, SwiftUI)   │
 │  └ DMA-BUF → Vulkan → CUDA    │   UDP, Noise XX   │  ├ VideoToolbox decode        │
 │ NVENC (direct) / FFmpeg       │ ─── video+FEC ──▶ │  ├ Metal presentation         │
 │ libei input, KWin integration │ ◀── input ─────── │  └ input, cursor, clipboard   │
 │ Opus audio, clipboard         │ ◀── feedback ──── │ libcontinuum_viewer (Rust):   │
 └───────────────────────────────┘                   │  reassembly, FEC, crypto      │
                                                     └───────────────────────────────┘
```

The protocol crate is sans-IO and unit-tested. Every video packet carries
the host's capture time, and the viewer keeps an NTP-style clock offset, so
the stats overlay shows live latency from capture to screen. The design,
and the measurement behind each decision, is in
[docs/ARCHITECTURE.md](docs/ARCHITECTURE.md).

**Trust.** Each side has a long-lived X25519 key (the host's is
`~/.config/continuum/host.key`). Sessions use
`Noise_XX_25519_ChaChaPoly_BLAKE2s`. Keys are pinned on first use, and the
host only accepts viewers it has paired with.

## Getting started

### Host on Linux

You need:
- Rust (stable);
- FFmpeg 7 or later with development headers (with VAAPI and/or NVENC);
- PipeWire development headers;
- libopus;
- a compositor whose portal implements RemoteDesktop and ScreenCast
  (KDE Plasma 6.1+ or GNOME 45+);
- for the zero-copy path, an NVIDIA GPU and driver.

```sh
cargo build --release -p continuum-host
target/release/continuum-host --pair
```

The first run shows the portal's screen-sharing dialog; later runs reuse its
restore token. `--pair` remembers each new viewer that connects. Run it once
per viewer, then drop the flag; unknown viewers are refused after that.

To keep the host running across logouts and reboots, install it as a systemd
user service. It starts with the graphical session, restarts if it exits,
and keeps the other flags you pass:

```sh
target/release/continuum-host --bitrate-mbps 20 --install-service
```

```sh
journalctl --user -u continuum-host -f
```

**Virtual display (KDE Plasma).** KWin only lets listed programs create
virtual outputs. Grant it once per build location, then restart the host:

```sh
target/release/continuum-host --install-desktop-file
```

This writes `~/.local/share/applications/dev.continuum.host.desktop`. The
viewer then opens on "Fit to window": a virtual output sized and timed to
your window. The physical monitors stay in the display picker. With
`kscreen-doctor` installed, the host also sets the output's refresh rate and
scale (otherwise it runs at 60 Hz). While the virtual display is streamed,
your windows move onto it, and back when you disconnect (`--no-move-windows`
leaves them where they are).

### Host on macOS

The Mac app hosts too, like Parsec: build it (see [Viewer on macOS](#viewer-on-macos);
`build.sh` bundles the host), then turn on **Settings → Hosting → Allow
connections to this Mac**. The host then runs in the background, with a menu
bar item showing who is connected. With hosting on, closing the last window
keeps Continuum in the menu bar without a Dock icon, and "Open at login"
starts it there.

macOS asks for two permissions for Continuum (Settings → Hosting shows them,
with buttons to grant them):
- **Screen & System Audio Recording**, to capture the displays and the
  system audio;
- **Accessibility**, to inject the viewer's keyboard and mouse. Without it
  viewers can watch but not control.

An ad-hoc-signed rebuild can lose these grants; allow them again.

To pair a viewer, turn on **Accept new viewers** (Settings or the menu bar),
then connect from the other Mac. It's remembered, and accepting turns itself
off when that viewer disconnects. Settings → Hosting also lists paired
viewers (with Forget), and sets the name, bitrate, frame rate, audio and
clipboard sharing.

Every display is offered, captured at its native pixel size; the cursor is
sent as data and drawn on the viewer. The host keeps the displays awake while
a viewer watches, and wakes them if they slept. "Faster encoding"
(`--capture-yuv`) captures in 4:2:0, about 2 ms faster per frame, but can't
send exact pixels for still regions.

Without the app, the host is a command-line program too (it then needs the
two permissions for your terminal); it needs FFmpeg (`brew install ffmpeg`)
and libopus (`brew install opus`):

```sh
cargo build --release -p continuum-host
target/release/continuum-host --pair
```

### Viewer on macOS

You need the Xcode command-line tools, Rust, FFmpeg and libopus
(`brew install ffmpeg opus`).

```sh
apps/macos/build.sh
```

```sh
open apps/macos/Continuum.app
```

The main window lists hosts found on your network and the ones you've used
recently; click one to connect. **+** in the toolbar connects by name or
address. Each stream opens in its own window, and closing it disconnects.
To connect straight away:

```sh
open apps/macos/Continuum.app --args 192.168.1.20:9870
```

## Using the viewer

Shortcuts while streaming (also in the Stream menu):

| | |
|---|---|
| ⌃⌥⌘F | Full screen |
| ⌃⌥⌘1–9 | Switch display |
| ⌃⌥⌘M | Show controls |
| ⌃⌥⌘S | Stats overlay (latency, bitrate, loss) |
| ⌃⌥⌘L | Pointer lock (relative mouse, for games) |
| ⌃⌥⌘A | Mute host audio |
| ⌃⌥⌘C | Clipboard sync on/off |
| ⌃⌥⌘0 | Reset the host's desktop zoom |
| ⌃⌥⌘D | Disconnect |
| ⌃⌥⌘Q | Quit |

**Use full screen for the lowest latency.** macOS then shows frames without
compositing the window: about 8 ms from decode to screen, against 25–68 ms
in a window. Full screen is edge to edge by default, covering the notch
strip, with the menu bar and Dock hidden.

Settings (⌘,) has five groups: Display, Input, Audio & Clipboard, Network
and Shortcuts. They cover:
- smooth presentation in a window (no tearing, more latency);
- macOS-style full screen in its own Space;
- exact pixels for still regions;
- sending ⌘Tab and other system shortcuts to the host (needs Accessibility
  permission);
- scroll direction, trackpad acceleration and speed;
- host audio and clipboard sync;
- preferring the local network over a VPN such as Tailscale.

## Host options

The defaults suit a fast LAN with an NVIDIA GPU. The most useful options:

| Option | Default | |
|---|---|---|
| `--bitrate-mbps N` | 40 | Bitrate ceiling; adaptive bitrate works below it |
| `--fps N` | 144 | Upper bound on encoded frames per second |
| `--codec auto\|hevc\|h264\|av1` | auto | HEVC with reference invalidation on direct NVENC, HEVC on a Mac, otherwise H.264 with intra refresh |
| `--yuv444` | off | HEVC 4:4:4: sharp coloured text while it moves, a little more bitrate |
| `--abr sensitive\|relaxed\|off` | sensitive | `relaxed` rides out flaky Wi-Fi; `off` is a fixed bitrate |
| `--fec F` | 0.10 | Parity as a fraction of data |
| `--refine-ms N` | 100 | Sharpen changed areas once the screen is still this long (0 = off) |
| `--lossless-ms N` | 250 | Send exact pixels once the screen is still this long (0 = off) |
| `--min-qp N` | 5 | Quality floor; caps how big frames can get |
| `--no-audio`, `--no-clipboard` | | Turn off audio or clipboard sync |
| `--no-virtual-display` | | Stream physical monitors only |
| `--keep-vrr` | | Leave variable refresh on (by default it's turned off on a streamed monitor, for even capture timing) |
| `--name NAME` | | Name advertised on the network |
| `--bind ADDR` | 0.0.0.0:9870 | UDP address to listen on |
| `--capture-yuv` | off | macOS: capture in 4:2:0 (faster encode, no lossless tiles) |
| `--vt-low-latency` | off | macOS: VideoToolbox's low-latency rate control (steadier frame sizes, 3–4 ms slower per frame) |

`continuum-host --help` lists everything else: NVENC preset and AQ, slices,
recovery mode, pacing, MTU and more. The architecture doc records what each
option measured.

## Performance

Measured on the development setup: an RTX 3060 host on KDE Plasma, and a
MacBook viewer with a 60 Hz display, on Wi-Fi.

| | |
|---|---|
| Encode, 2560×1440 HEVC (NVENC P1) | ~2.5 ms |
| Encode done → last packet sent (20 Mbps) | 1.5–2.3 ms |
| Network, Wi-Fi | ~10 ms |
| Decode (VideoToolbox) | ~1 ms |
| Decode → on screen, full screen | 7.7–8.2 ms (p95 10 ms) |
| Decode → on screen, windowed | 25–68 ms (macOS window compositing) |
| Settled text at 5 Mbps | 46–49 → 54–56 dB PSNR with refinement; exact pixels with lossless tiles |

On a Mac alone, the loopback test (test pattern host, 1080p60) measures about
1.5 ms from capture to frame received and about 4 ms to Metal present.

A Mac as host (M5 MacBook, built-in display at 2560×1664, HEVC, viewer on
the same Mac):

| | |
|---|---|
| Encode, default (BGRA capture, GPU conversion) | ~9.2 ms |
| Encode, `--capture-yuv` | ~7.3 ms |
| Composited on the display → frame received | 9.3 ms (7.6 ms with `--capture-yuv`) |

## Troubleshooting

- **"Remote Control Requested" dialog with the PC's monitors off.** The
  portal sometimes forgets its saved permission and asks again. Accept it
  over SSH:

  ```sh
  WAYLAND_DISPLAY=wayland-1 target/release/continuum-host --press-enter
  ```

  Restarting the host many times in quick succession can make the portal
  ask again.
- **Tearing in a window:** turn on Settings → Display → Smooth presentation
  in a window, or use full screen, which doesn't tear.
- **Scrolling too fast or the wrong way:** Settings → Input has scroll
  direction, trackpad acceleration and speed.
- **Desktop zoomed in by accident:** ⌘ reaches KDE as Meta, and Meta +
  scroll zooms. Press ⌃⌥⌘0.

## Development

| Path | |
|---|---|
| `crates/continuum-core` | Sans-IO protocol: wire format, Noise sessions, FEC, adaptive bitrate |
| `crates/continuum-host` | Host binary: capture, encode, input, server loop |
| `crates/continuum-viewer-ffi` | Viewer core as a C static library (`include/continuum.h`), plus the `probe` CLI |
| `apps/macos` | Mac app (SwiftPM): viewer, and host through the bundled host binary |
| `docs/ARCHITECTURE.md` | Design and measurements |

```sh
cargo test --workspace
```

```sh
cargo fmt --all
```

`cargo fmt` uses a 2-space indent; see `rustfmt.toml`.

You can test on one Mac. The host streams the Mac's own screen (or a
synthetic source with `--source testpattern`), and `probe` is a headless
viewer that prints per-second stats and can save the stream:

```sh
cargo run --release -p continuum-host -- --trust-any --no-mdns --bind 127.0.0.1:9870
```

```sh
cargo run --release -p continuum-viewer-ffi --example probe -- 127.0.0.1:9870 5 /tmp/out.h265
```

Environment variables for testing:

| Variable | Effect |
|---|---|
| `CONTINUUM_TEST_DROP=every_ms:for_ms` | Viewer: drop all video for `for_ms` once per `every_ms` |
| `CONTINUUM_TRACE_PRESENT=1` | Viewer: log the present timeline every 30th frame |
| `CONTINUUM_FULLSCREEN=1` | Viewer: start in full screen |

The probe also drives the host for input and clipboard tests
(`CONTINUUM_PROBE_WIGGLE`, `_CLICK`, `_TYPE`, `_SCROLL`, `_CLIPBOARD`,
`_CURSOR`, `_AUDIO`); see the top of `examples/probe.rs`.

## Licence

MPL-2.0, as declared in `Cargo.toml`. There's no LICENSE file yet.

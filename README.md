# Continuum

Continuum is a local-first remote desktop built for very low latency. You
use the computer next to you, or across the house, from your Mac or Linux
PC as if you were sitting at it. That computer can be a Linux PC or a Mac.

There are no accounts, cloud services or relay servers. Hosts announce
themselves on your network, and viewer and host recognise each other by
pinned keys. Video travels over a custom encrypted UDP transport with
forward error correction. Every stage is tuned, from zero-copy GPU capture
to how the Mac presents frames, and latency is measured, not assumed.

| | Status |
|---|---|
| **Host: Linux (Wayland)** | Working. KDE Plasma and GNOME through the desktop portal; NVIDIA via direct NVENC, AMD/Intel via VAAPI |
| **Viewer: macOS** | Working. Native AppKit/Metal app that also hosts, macOS 14+ |
| **Viewer: Linux** | Working. The Linux app views and hosts. Wayland (KDE Plasma), Vulkan, hardware decode that keeps frames on the GPU |
| **Host: macOS** | Working. Built into the Mac app (Settings → Hosting), or as a command-line host. ScreenCaptureKit, VideoToolbox HEVC, macOS 14+ |
| Host: Windows | Planned |

## Highlights

- **Zero-copy capture and encode on NVIDIA.** Captured frames go from PipeWire
  DMA-BUFs through Vulkan into CUDA and straight to NVENC, driven directly
  rather than through FFmpeg. Encoding takes about 2.5 ms per 1440p frame on
  an RTX 3060.
- **Recovery without keyframes.** Reed-Solomon FEC repairs most losses.
  When a frame is lost anyway, the encoder stops referencing it
  (reference-frame invalidation) and the stream carries on from the last
  good frame. This needs direct NVENC; other encoders recover with a
  keyframe.
- **Sharp text.** Once the screen settles, the areas that changed get
  re-encoded at higher quality (static refinement), then
  replaced by their exact pixels as lossless tiles drawn over the video.
  Optional HEVC 4:4:4 keeps coloured text crisp while it moves.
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
- **One app to view and host,** on the Mac and on Linux. Turn on hosting
  and other computers can stream this one. It runs in the background (a
  menu bar item on the Mac, a tray item on Linux), and can start at login.
- **A Mac app that feels native:**
  - A small main window listing hosts on your network and recent ones, in
    Liquid Glass.
  - Each stream in its own window, with edge-to-edge full screen.
  - Searchable settings.
  - Pointer lock, and system shortcuts sent to the host.
- **A Linux app that feels native on KDE Plasma:**
  - Your colour scheme, accent colour, font and icon theme, following a
    theme change without a restart.
  - Decoded frames stay on the GPU from decode to screen (Vulkan Video,
    NVDEC or VAAPI), and full screen shows each one as soon as it's
    decoded: about 2 ms to the display.
  - A tray item, notifications when someone connects to this PC, and a
    stream window that reconnects by itself after a network blip.

## How it works

```
 HOST (continuum-host, Rust)                         VIEWERS (the apps)
 ┌───────────────────────────────┐                   ┌───────────────────────────────┐
 │ Linux (Wayland)               │                   │ macOS: Swift app              │
 │  ├ portal + PipeWire capture  │                   │  ├ VideoToolbox decode        │
 │  ├ DMA-BUF → Vulkan → CUDA    │                   │  └ Metal presentation         │
 │  ├ NVENC (direct) / VAAPI     │   UDP, Noise XX   │ Linux: Rust app (GPUI)        │
 │  └ libei input, KWin          │ ─── video+FEC ──▶ │  ├ Vulkan Video / NVDEC /     │
 │ macOS                         │ ◀── input ─────── │  │ VAAPI decode, on the GPU   │
 │  ├ ScreenCaptureKit capture   │ ◀── feedback ──── │  └ Vulkan presentation        │
 │  ├ VideoToolbox HEVC          │                   │ libcontinuum_viewer (Rust):   │
 │  └ CGEvent input              │                   │  reassembly, FEC, crypto,     │
 ├───────────────────────────────┤                   │  audio, input, clock sync     │
 │ Shared: server loop, pacing,  │                   ├───────────────────────────────┤
 │ adaptive bitrate, FEC, audio, │                   │ Hosting: runs continuum-host  │
 │ clipboard, cursor, mDNS       │                   │ (the host on the left)        │
 └───────────────────────────────┘                   └───────────────────────────────┘
```

The protocol crate is sans-IO and unit-tested. Every video packet carries
the host's capture time, and the viewer keeps an NTP-style clock offset, so
the stats overlay shows live latency from capture to screen. The design,
and the measurement behind each decision, is in
[docs/ARCHITECTURE.md](docs/ARCHITECTURE.md).

**Trust.** Each side has a long-lived X25519 key. The host keeps its key
(`host.key`) and its paired viewers (`viewers`) in `~/.config/continuum/`
on Linux and `~/Library/Application Support/continuum/` on macOS. Sessions use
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

The Mac app is a host too, so you view and host from the same app.
`build.sh` bundles the host into it (see [Viewer on macOS](#viewer-on-macos)).

1. In Continuum, open **Settings → Hosting** and turn on **Allow
   connections to this Mac**. The host starts in the background.
2. Grant the two permissions that page lists. Each has a button that asks
   macOS for it, or opens the right pane of System Settings:
   - **Screen Recording**, to capture the displays and system audio;
   - **Accessibility**, to type and click for viewers. Without it, viewers
     can watch but not control.
3. Turn on **Accept new viewers**, then connect from the other Mac. That
   viewer is paired and remembered, and accepting turns itself off once it
   disconnects. Other unknown viewers are refused.

**Menu bar.** While hosting is on, a menu bar item shows:
- the host's state and who is connected;
- a viewer that was just refused, with a shortcut to accept new viewers;
- this Mac's key fingerprint and address (click to copy);
- buttons for any missing permissions;
- the host log.

Closing the last window keeps Continuum running in the menu bar, without a
Dock icon. With **Open at login** on, it starts there when you log in.

**Settings → Hosting** also has:
- the name viewers see, and whether this Mac shows on the local network;
- maximum bitrate, maximum frame rate and adaptive bitrate;
- **Faster encoding:** capture in 4:2:0, about 2 ms faster per frame, but
  still regions can't be sent as exact pixels;
- **Steady frame sizes:** VideoToolbox's low-latency rate control;
- sharing this Mac's audio and clipboard;
- paired viewers, each with **Forget**.

Quality changes wait until no viewer is connected, then restart the host.

Viewers can switch between all of this Mac's displays, each captured at its
native pixel size. The host keeps the displays awake while someone is
watching, and wakes them if they were asleep.

**Not yet on a Mac host:**
- a virtual display;
- input at the login window (macOS blocks it);
- displays plugged in or changed while the host runs (restart the host);
- several displays at once, which hasn't been tested.

**Command-line host.** The host also runs on its own. It then needs the two
permissions granted to your terminal app. Building it needs FFmpeg and
libopus (`brew install ffmpeg opus`):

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

**Signing.** macOS keeps Screen Recording and Accessibility permissions
only while the app's signing identity stays the same. `build.sh` signs with
a self-signed "Continuum Local Signing" certificate from your login
keychain if there is one, so permissions survive rebuilds. Otherwise it
signs ad hoc, and every rebuild needs the permissions again. Set
`CONTINUUM_SIGN_IDENTITY` to use another identity. To create the
certificate once:

```sh
cd "$(mktemp -d)"
printf '[req]\ndistinguished_name=dn\nx509_extensions=ext\nprompt=no\n[dn]\nCN=Continuum Local Signing\n[ext]\nbasicConstraints=critical,CA:false\nkeyUsage=critical,digitalSignature\nextendedKeyUsage=critical,codeSigning\n' > cert.cnf
/usr/bin/openssl req -x509 -newkey rsa:2048 -nodes -days 3650 -config cert.cnf -keyout key.pem -out cert.pem
/usr/bin/openssl pkcs12 -export -name "Continuum Local Signing" -inkey key.pem -in cert.pem -out id.p12 -passout pass:continuum
security import id.p12 -k ~/Library/Keychains/login.keychain-db -P continuum -T /usr/bin/codesign
rm key.pem id.p12
```

The main window lists hosts found on your network and the ones you've used
recently; click one to connect. **+** in the toolbar connects by name or
address. Each stream opens in its own window, and closing it disconnects.
To connect straight away:

```sh
open apps/macos/Continuum.app --args 192.168.1.20:9870
```

### Linux app

`continuum` views other hosts and hosts this PC, like the Mac app. It runs
on Wayland; KDE Plasma is the target. You need, on top of the host's
requirements: a Vulkan driver, `glslc` (shaderc) to build the shaders, and
for hardware decoding FFmpeg with NVDEC (NVIDIA) or VAAPI (AMD/Intel).

```sh
cargo build --release -p continuum-linux -p continuum-host
target/release/continuum
```

To add it to the application launcher (with its icon), once per build
location, or use Settings → About → Add:

```sh
target/release/continuum --install-desktop-file
```

- It looks like a KDE application: your Plasma colour scheme (and accent
  colour), font and icon theme, Breeze where Plasma has none, and it
  follows a theme change without a restart.
- The main window lists hosts on your network and recent ones; click one to
  connect (or choose with ↑ ↓ and press Enter), or use **Connect…**
  (Ctrl+L) for a name or address. `continuum 192.168.1.20:9870` connects
  straight away. F5 refreshes, Ctrl+, opens Settings, Ctrl+W closes a
  window, Ctrl+Q quits.
- Each stream opens in its own window. Move the pointer to its top edge
  for the controls (display, full screen, stats, pointer lock, mute,
  clipboard, disconnect; hover one for its name and shortcut). The
  shortcuts are in [Using the viewer](#using-the-viewer).
- While streaming, the tray item has a Stream menu: the host's displays,
  full screen, stats, pointer lock, mute, clipboard sync, reset zoom and
  disconnect.
- **Settings → Hosting → Allow connections to this PC** runs
  `continuum-host` (found next to `continuum`, on `PATH`, or at
  `CONTINUUM_HOST_BIN`) in the background, with a tray item for status,
  pairing, the fingerprint and the log. Pairing works as on the Mac: turn on
  **Accept new viewers**, then connect. A notification tells you when
  someone starts viewing this PC, and when a viewer that isn't paired is
  turned away (its **Accept new viewers** button pairs the next one).
- If you installed the host as a systemd service (`--install-service`), it
  stays the host: the app shows its viewers and doesn't start another one.
- Resizing a stream window keeps the host display's shape, so there are no
  black bars (a setting under Display).
- If the host goes away mid-stream (a restart, a network blip), the
  window waits and reconnects by itself, for about half a minute.
- In full screen, frames are shown the moment they're decoded (tearing
  allowed): about 2 ms from decode to the display on the development PC,
  6 ms from capture on the host. Settings → Display → Lowest latency in
  full screen turns it off.
- Decoded pictures stay on the GPU from decode to screen. Vulkan Video
  decodes into images the renderer draws from (NVIDIA, and AMD/Intel with
  Mesa); without it, NVDEC's pictures are copied into Vulkan images on the
  GPU, and VAAPI's are shared with Vulkan as DMA-BUFs (AMD/Intel). A
  decoder that can't handle the stream (an older driver without AV1, say)
  hands it to the next one; software is the last resort.
  `CONTINUUM_HWDEC=cuda|vaapi|vulkan|none` picks the decoder;
  `CONTINUUM_LOG_STATS=1` logs stats every second, including the decoder
  and whether its pictures stay on the GPU.

## Using the viewer

Shortcuts while streaming (also in the Stream menu on the Mac, and the tray
item's Stream menu on Linux). They stay with the viewer and never reach the
host:

| Mac | Linux | |
|---|---|---|
| ⌃⌥⌘F | Ctrl+Alt+Shift+F | Full screen |
| ⌃⌥⌘1–9 | Ctrl+Alt+Shift+1–9 | Switch display |
| ⌃⌥⌘M | Ctrl+Alt+Shift+M | Show controls |
| ⌃⌥⌘S | Ctrl+Alt+Shift+S | Stats overlay (latency, bitrate, loss) |
| ⌃⌥⌘L | Ctrl+Alt+Shift+L | Pointer lock (relative mouse, for games) |
| ⌃⌥⌘A | Ctrl+Alt+Shift+A | Mute host audio |
| ⌃⌥⌘C | Ctrl+Alt+Shift+C | Clipboard sync on/off |
| ⌃⌥⌘0 | Ctrl+Alt+Shift+0 | Reset the host's desktop zoom |
| ⌃⌥⌘D | Ctrl+Alt+Shift+D | Disconnect |
| ⌃⌥⌘Q | Ctrl+Alt+Shift+Q | Quit |

**Use full screen for the lowest latency.** Both apps then show frames
without the desktop compositing the window:
- On the Mac: about 8 ms from decode to screen, against 25–68 ms in a
  window. Full screen is edge to edge by default, covering the notch strip,
  with the menu bar and Dock hidden.
- On Linux (KDE Plasma): about 2 ms, against about 14 ms in a window. Each
  frame is shown as soon as it's decoded, which can tear; Settings →
  Display → Lowest latency in full screen turns that off.

Settings (⌘, on the Mac, Ctrl+, on Linux) has the same groups in both apps:
Display, Input, Audio & Clipboard, Network, Hosting and Shortcuts (and
About on Linux). Hosting is covered in [Host on macOS](#host-on-macos) and
[Linux app](#linux-app); the others cover:
- smooth presentation in a window (no tearing, more latency);
- on the Mac, macOS-style full screen in its own Space; on Linux, keeping
  the window at the host display's shape and opening streams in full
  screen;
- exact pixels for still regions;
- sending system shortcuts to the host (⌘Tab on the Mac, which needs
  Accessibility permission; Alt+Tab and Meta on Linux);
- scroll direction and speed (and trackpad acceleration on the Mac);
- host audio and clipboard sync;
- preferring the local network over a VPN such as Tailscale.

## Host options

The apps set these from Settings → Hosting. For a command-line host, the
defaults suit a fast LAN. The most useful options:

| Option | Default | |
|---|---|---|
| `--bitrate-mbps N` | 40 | Bitrate ceiling; adaptive bitrate works below it |
| `--fps N` | 144 | Upper bound on encoded frames per second |
| `--codec auto\|hevc\|h264\|av1` | auto | HEVC with reference invalidation on direct NVENC, HEVC on a Mac, otherwise H.264 with intra refresh |
| `--yuv444` | off | HEVC 4:4:4: sharp coloured text while it moves, a little more bitrate |
| `--abr sensitive\|relaxed\|off` | sensitive | `relaxed` rides out flaky Wi-Fi; `off` is a fixed bitrate |
| `--fec F` | 0.10 | Parity as a fraction of data |
| `--refine-ms N` | 100 | Sharpen changed areas once the screen is still this long (0 = off; direct NVENC or a Mac host) |
| `--lossless-ms N` | 250 | Send exact pixels once the screen is still this long (0 = off) |
| `--min-qp N` | 5 | Quality floor; caps how big frames can get |
| `--no-audio`, `--no-clipboard` | | Turn off audio or clipboard sync |
| `--no-virtual-display` | | Linux: stream physical monitors only |
| `--keep-vrr` | | Linux: leave variable refresh on (by default it's turned off on a streamed monitor, for even capture timing) |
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

The Linux app on the same PC as the host (RTX 3060, test pattern host over
loopback, H.264):

| | |
|---|---|
| Capture → presented, 1080p144, Vulkan Video | 4.9 ms (p95 5.5) |
| Decode → on screen, full screen at 1440p 144 Hz | 2.3 ms (p95 2.6) |
| Capture → on screen, full screen at 1440p 144 Hz | 6.3 ms |
| Decode → on screen, windowed, 4K 60 Hz | 14.0 ms (KWin compositing) |
| Click on a host → first picture | 0.2–0.3 s |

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
  scroll zooms. Press ⌃⌥⌘0 (Ctrl+Alt+Shift+0 in the Linux app).
- **A viewer is refused** ("… refused this PC: it isn't paired yet"): the
  host hasn't paired with it. On the host, turn on **Accept new viewers**
  (Mac: the menu bar item; Linux app: Settings → Hosting or the tray item;
  command-line host: run it with `--pair`), then connect again.
- **Mac host: viewers can watch but not control,** or can't see anything:
  a permission is missing (Accessibility to control, Screen Recording to
  see). Settings → Hosting and the menu bar item show which, with a button
  to grant it. An ad-hoc-signed rebuild drops these permissions; see
  [Signing](#viewer-on-macos).
- **"Malware Blocked" when opening the app:** it was signed with a revoked
  certificate. Rebuild it with a valid identity or ad hoc
  (`CONTINUUM_SIGN_IDENTITY=- apps/macos/build.sh`).
- **The host isn't starting:** open Host Log from the menu bar item (Mac)
  or the tray item (Linux app).
- **Linux app: no hardware decoding,** or the stats say "+ copy": the
  stats line names the decoder and whether its pictures stay on the GPU.
  `CONTINUUM_HWDEC=vulkan|cuda|vaapi` tries one in particular; with a
  system-wide `LIBVA_DRIVER_NAME`, VAAPI loads that driver on every GPU.

## Development

| Path | |
|---|---|
| `crates/continuum-core` | Sans-IO protocol: wire format, Noise sessions, FEC, adaptive bitrate |
| `crates/continuum-host` | Host binary: capture, encode, input, server loop |
| `crates/continuum-viewer-ffi` | Viewer core as a C static library (`include/continuum.h`), plus the `probe` CLI |
| `apps/macos` | Mac app (SwiftPM): viewer, and host through the bundled host binary |
| `apps/linux` | Linux app (Rust, GPUI, Vulkan): viewer, and host through `continuum-host` |
| `docs/ARCHITECTURE.md` | Design and measurements |

```sh
cargo test --workspace
```

```sh
cargo fmt --all
```

The Linux app has end-to-end tests that run in nested, virtual KWins on
their own session bus, so they don't touch your desktop or a host you run:
input (typed into the app through KWin's EIS, checked in the host's log),
hosting (pairing through a notification's button, the tray menu) and
clipboard (both ways, between two KWins). The hosting test needs
PyGObject.

```sh
cargo build --release -p continuum-linux -p continuum-host
cargo build --release -p continuum-host --examples
cargo build --release -p continuum-viewer-ffi --example probe
cargo build -p continuum-host --example eis_inject
apps/linux/tests/input_e2e.sh
apps/linux/tests/hosting_e2e.sh
apps/linux/tests/clipboard_e2e.sh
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
| `CONTINUUM_DEBUG_CAPTURE=<file.ppm>` | Linux app: save the stream window's presented image after 240 pictures (`CONTINUUM_DEBUG_CAPTURE_AFTER=N` changes the count) |
| `CONTINUUM_DEBUG_HUD=1` | Linux app: stats overlay on from the start |
| `CONTINUUM_DEBUG_DUMP=<file>` | Linux app: append every access unit fed to the decoder (Annex-B) |
| `CONTINUUM_DEBUG_DOWNLOAD=1` | Linux app: copy decoded pictures through system memory instead of keeping them on the GPU |
| `CONTINUUM_VULKAN_DEVICE=<name>` | Linux app: the GPU to decode and present with |
| `CONTINUUM_AUDIO_FRAMES=<n>` | Linux app: audio output frames per callback (default 240; 0 = the device's default) |
| `CONTINUUM_TESTPATTERN_FPS=<n>` | Host test pattern: draw at this rate |
| `CONTINUUM_TESTPATTERN_STILL=1` | Host test pattern: the bars stay still (lossless tiles get still areas) |
| `CONTINUUM_TESTPATTERN_AUDIO=tone\|silence` | Host test pattern: send audio (a 440 Hz tone at −20 dBFS, or silence) |
| `CONTINUUM_TESTPATTERN_CLIPBOARD=1` | Host test pattern (Linux): use this Wayland session's clipboard |

The probe also drives the host for input and clipboard tests
(`CONTINUUM_PROBE_WIGGLE`, `_CLICK`, `_TYPE`, `_SCROLL`, `_CLIPBOARD`,
`_CURSOR`, `_AUDIO`); see the top of `examples/probe.rs`.

## Licence

MPL-2.0, as declared in `Cargo.toml`. There's no LICENSE file yet.

# User guide

- [The Linux app](#the-linux-app)
- [The Mac app](#the-mac-app)
- [Hosting](#hosting): on Linux, on a Mac, host options
- [Performance](#performance)
- [Troubleshooting](#troubleshooting)

## The Linux app

`continuum` views other hosts and hosts this PC. It runs on Wayland, with
KDE Plasma as the target. Besides the host's requirements (below), it
needs a Vulkan driver, `glslc` (shaderc) to build the shaders, and FFmpeg
with NVDEC (NVIDIA) or VAAPI (AMD/Intel) for hardware decoding.

```sh
cargo build --release -p continuum-desktop-linux -p continuum-host
target/release/continuum
```

`target/release/continuum --install-desktop-file` adds it to the
application launcher with its icon, once per build location. Settings →
About → Add does the same.

- **Your desktop's look.** It takes your Plasma colour scheme (and accent
  colour), font and icon theme, with Breeze where Plasma has none, and
  follows a theme change without a restart.
- **The main window** lists hosts on your network and recent ones. Click
  one to connect, or choose with ↑ ↓ and press Enter. **Connect…** (Ctrl+L)
  takes a name or address, and `continuum 192.168.1.20:9870` connects
  straight away. F5 refreshes, Ctrl+, opens Settings, Ctrl+W closes a
  window, Ctrl+Q quits.
- **Each stream opens in its own window.** Its controls show at the top
  edge; hover one for its name and shortcut. While streaming, the tray
  item has a Stream menu with the same actions.
- **Stats** (Ctrl+Alt+Shift+S): frame rate, bitrate and latency to the
  screen; where that time goes, from the host's wait and encode to the
  display; a minute of latency; and the round trip, loss, decoder and the
  host's encoder.
- **Resizing keeps the host display's shape,** so there are no black bars
  (Settings → Display).
- **Reconnecting:** if the host goes away mid-stream (a restart, a network
  blip), the window waits and reconnects by itself for about half a
  minute.
- **Full screen** shows each frame as soon as it's decoded, which can
  tear: about 2 ms from decode to the display. Settings → Display →
  Lowest latency in full screen turns it off.
- **Decoding** keeps pictures on the GPU: Vulkan Video, else NVDEC (copied
  into Vulkan images on the GPU) or VAAPI (shared as DMA-BUFs), software
  last. A decoder that can't handle the stream hands it to the next one.
  `CONTINUUM_HWDEC=cuda|vaapi|vulkan|none` picks one, and
  `CONTINUUM_LOG_STATS=1` logs the stats every second.
- **Hosting:** Settings → Hosting → Allow connections to this PC runs
  `continuum-host` in the background (found next to `continuum`, on
  `PATH`, or at `CONTINUUM_HOST_BIN`). A tray item shows its status,
  pairing, the fingerprint and the log. A notification tells you when
  someone starts viewing this PC, and when a viewer that isn't paired is
  turned away; its **Accept new viewers** button pairs the next one. If
  you installed the host as a systemd service, the service stays the host:
  the app shows its viewers and doesn't start another.

## The Mac app

You need the Xcode command-line tools, Rust, FFmpeg and libopus
(`brew install ffmpeg opus`).

```sh
continuum-macos/build.sh
open continuum-macos/Continuum.app
```

The main window shows hosts on your network and recent ones as tiles,
each with a picture of that host's screen from your last session. The
sidebar narrows them to This Network or Recents, the toolbar switches
between icons and a list and searches, and **+** (or ⌘N) connects by name
or address. Double-click a host, or select it and press Return, to
connect; right-click it for Get Info, Rename and Remove from Recents. Each
stream opens in its own window, and closing it disconnects. To connect
straight away:

```sh
open continuum-macos/Continuum.app --args 192.168.1.20:9870
```

A stream window's title is the host, with the display and bitrate under
it. Its toolbar has a display menu, a live summary (click it, or the info
button, for Connection Info: frame rate, bitrate, latency, loss, the host's
encoder and the audio buffer) and the controls; View → Customize Toolbar…
rearranges them. Keys go to the host once you click the stream; clicking
the toolbar, or its keyboard button, keeps them on the Mac. With pointer lock on, the host's cursor is still drawn wherever
the host shows one (on a desktop, not in a game that hides it).

**Debug panel** (View → Show Debug Panel, ⌃⌥⌘G) draws over the stream
while it's open: outlines around the lossless tiles in use, and fading
flashes where tiles arrive, where the host re-encodes still regions
sharper, where the screen changed, and on keyframes and refresh waves.
Each can be turned off, and the panel counts tiles (including those
moved with scrolled content rather than dropped), sharpening passes and
keyframes. The region flashes need a host with this release.

**Screenshots** (the camera button, the File menu or ⌃⌥⌘P / ⌃⌥⌘R)
save to where macOS saves screenshots, the Desktop unless changed, or
copy to the clipboard. With exact pixels for still regions on, the host
first sends exact pixels for the whole screen, so text is sharp. For a
region, the picture freezes while you drag one out (Escape cancels), and
nothing is sent to the host until the shot is taken.

**Recording** (the record button, the File menu or ⌃⌥⌘V / ⌃⌥⌘B) makes
a movie of the stream or a region: HEVC from the Mac's encoder, with the
host audio in AAC. It goes to Movies, or to the clipboard as a movie file
to paste into Finder or a chat. While a region is recorded, the rest of
the stream is dimmed, with the time and Stop beside it (none of that is
in the movie). The record menu's options draw the host cursor (on by
default), clicks and keys pressed into the movie, and leave the audio
out. A recording stops when you switch to a display of another size, or
disconnect, and keeps what it has.

Full screen is edge to edge by default, covering the notch strip, with the
menu bar and Dock hidden. It shows frames about 8 ms after they're
decoded, against 25–68 ms in a window.

Settings (⌘,) has four panes:

- **General:** clipboard sharing and muting while streaming, sending ⌘Tab
  and other system shortcuts to the host (needs Accessibility), preferring
  the local network over a VPN such as Tailscale, and scroll direction and
  speed.
- **Display:** macOS-style full screen in its own Space, smooth
  presentation in a window, and exact pixels for still regions.
- **Sharing:** hosting this Mac (see [On a Mac](#on-a-mac)).
- **Advanced:** scroll acceleration, aligning frames to this display
  (experimental), and the host's encoding options.

### Signing the Mac app

macOS keeps the Screen Recording and Accessibility permissions only while
the app's signing identity stays the same. `build.sh` signs with a
self-signed "Continuum Local Signing" certificate from your login keychain
if there is one, so permissions survive rebuilds. Otherwise it signs ad
hoc, and every rebuild needs the permissions again.
`CONTINUUM_SIGN_IDENTITY` picks another identity. To create the
certificate once:

```sh
cd "$(mktemp -d)"
printf '[req]\ndistinguished_name=dn\nx509_extensions=ext\nprompt=no\n[dn]\nCN=Continuum Local Signing\n[ext]\nbasicConstraints=critical,CA:false\nkeyUsage=critical,digitalSignature\nextendedKeyUsage=critical,codeSigning\n' > cert.cnf
/usr/bin/openssl req -x509 -newkey rsa:2048 -nodes -days 3650 -config cert.cnf -keyout key.pem -out cert.pem
/usr/bin/openssl pkcs12 -export -name "Continuum Local Signing" -inkey key.pem -in cert.pem -out id.p12 -passout pass:continuum
security import id.p12 -k ~/Library/Keychains/login.keychain-db -P continuum -T /usr/bin/codesign
rm key.pem id.p12
```

## Hosting

**Keys and pairing.** Each side has a long-lived X25519 key, and sessions
use `Noise_XX_25519_ChaChaPoly_BLAKE2s`. Keys are pinned on first use. The
host keeps its key (`host.key`) and its paired viewers (`viewers`) in
`~/.config/continuum/` on Linux and
`~/Library/Application Support/continuum/` on macOS, and only accepts
viewers it has paired with.

### On Linux

You need:
- Rust (stable);
- FFmpeg 7 or later with development headers (with VAAPI and/or NVENC);
- PipeWire development headers;
- libopus;
- a compositor whose portal implements RemoteDesktop and ScreenCast (KDE
  Plasma 6.1+ or GNOME 45+);
- for the zero-copy path, an NVIDIA GPU and driver.

```sh
cargo build --release -p continuum-host
target/release/continuum-host --pair
```

The first run shows the portal's screen-sharing dialog; later runs reuse
its permission. `--pair` remembers each new viewer that connects. Run it
once per viewer, then drop the flag.

To keep the host running across logouts and reboots, install it as a
systemd user service. It starts with the graphical session, restarts if
it exits, and keeps the other flags you pass:

```sh
target/release/continuum-host --bitrate-mbps 20 --install-service
journalctl --user -u continuum-host -f
```

**Virtual display (KDE Plasma).** KWin only lets listed programs create
virtual outputs. Grant it once per build location, then restart the host:

```sh
target/release/continuum-host --install-desktop-file
```

This writes `~/.local/share/applications/dev.continuum.host.desktop`.
Viewers then open on "Fit to window": a virtual output sized and timed to
their window, with the physical monitors still in the display picker. With
`kscreen-doctor` installed, the host also sets the output's refresh rate
and scale (otherwise it runs at 60 Hz). While the virtual display is
streamed, your windows move onto it, and back when the viewer disconnects
(`--no-move-windows` leaves them where they are).

### On a Mac

The Mac app is a host too; `build.sh` bundles the host into it.

1. In Continuum, open **Settings → Sharing** and turn on **Allow
   connections to this Mac**. The host starts in the background.
2. Grant the two permissions that page lists. Each has a button that asks
   macOS for it or opens the right pane of System Settings:
   - **Screen Recording**, to capture the displays and system audio;
   - **Accessibility**, to type and click for viewers. Without it, viewers
     can watch but not control.
3. Turn on **Accept new viewers**, then connect from the other computer.

While hosting is on, a menu bar item shows the host's state and who is
connected, a viewer that was just refused (with a shortcut to accept new
viewers), this Mac's fingerprint and address, buttons for missing
permissions, and the host log. Closing the last window keeps Continuum in
the menu bar, without a Dock icon; with **Open at login** on, it starts
there when you log in.

Settings → Sharing also has the name viewers see, whether this Mac shows
on the network, audio and clipboard sharing, and the paired viewers, each
with **Forget**. Settings → Advanced has the maximum bitrate, frame rate
and adaptive bitrate; **Faster encoding** (4:2:0 capture, about 2 ms
faster per frame, but no exact pixels for still regions); and **Steady
frame sizes** (VideoToolbox's low-latency rate control). Quality changes
wait until no viewer is connected, then restart the host.

Viewers can switch between all of this Mac's displays, each captured at
its native pixel size. The host keeps the displays awake while someone is
watching, and wakes them if they were asleep.

Not yet on a Mac host: a virtual display; input at the login window
(macOS blocks it); displays plugged in or changed while the host runs
(restart the host); several displays at once (untested).

The host also runs on its own, with the two permissions granted to your
terminal app:

```sh
cargo build --release -p continuum-host
target/release/continuum-host --pair
```

### Host options

The apps set these from Settings (Hosting on Linux; Sharing and Advanced
on a Mac). For a command-line host, the
defaults suit a fast LAN.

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
| `--no-tile-moves` | | Drop exact pixels when content scrolls instead of moving them with it (also `CONTINUUM_NO_TILE_MOVES=1`) |
| `--no-gpu-detect` | | Linux: trust the compositor's damage instead of comparing frames on the GPU (also `CONTINUUM_NO_GPU_DETECT=1`) |
| `--min-qp N` | 5 | Quality floor; caps how big frames can get |
| `--no-audio`, `--no-clipboard` | | Turn off audio or clipboard sync |
| `--no-virtual-display` | | Linux: stream physical monitors only |
| `--keep-vrr` | | Linux: leave variable refresh on (by default it's turned off on a streamed monitor, for even capture timing) |
| `--name NAME` | | Name advertised on the network |
| `--bind ADDR` | 0.0.0.0:9870 | UDP address to listen on |
| `--capture-yuv` | off | macOS: capture in 4:2:0 (faster encode, no exact pixels) |
| `--vt-low-latency` | off | macOS: VideoToolbox's low-latency rate control (steadier frame sizes, 3–4 ms slower per frame) |

`continuum-host --help` lists the rest: NVENC preset and AQ, slices,
recovery mode, pacing, MTU and more.

When the Linux app hosts, the host's log goes to the app's Hosting log
and, prefixed `host:`, to the app's stderr. `CONTINUUM_HOST_LOG` sets its
level, e.g. `CONTINUUM_HOST_LOG=debug target/release/continuum`, or
`continuum_host=trace` for per-frame timings.

## Performance

A Linux host (RTX 3060, KDE Plasma) and a MacBook viewer with a 60 Hz
display, on Wi-Fi:

| | |
|---|---|
| Encode, 2560×1440 HEVC (NVENC P1) | ~2.5 ms |
| Encode done → last packet sent (20 Mbps) | 1.5–2.3 ms |
| Network, Wi-Fi | ~10 ms |
| Decode (VideoToolbox) | ~1 ms |
| Decode → on screen, full screen | 7.7–8.2 ms (p95 10 ms) |
| Decode → on screen, windowed | 25–68 ms (macOS window compositing) |
| Settled text at 5 Mbps | 46–49 → 54–56 dB PSNR with refinement; exact pixels with lossless tiles |

The Linux app on the same PC as the host (test pattern host over loopback,
H.264):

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

On a Mac alone, the loopback test (test pattern host, 1080p60) measures
about 1.5 ms from capture to frame received and about 4 ms to Metal
present.

The threads that frames and input pass through run at raised priority,
so a busy CPU (a build, a game) doesn't slow the stream. On Linux they're
real-time: with every core busy, latency stayed where it was idle. On a
Mac they get the highest QoS class (not measured yet). The logs say what
they got (`encode thread: SCHED_FIFO 1`); see
[the architecture](ARCHITECTURE.md#thread-priority).

## Troubleshooting

- **A viewer is refused** ("… isn't paired yet"): on the host, turn on
  **Accept new viewers** (Settings → Hosting on Linux, Settings → Sharing
  on a Mac, the menu bar item or the tray item; for a command-line host, `--pair`), then connect again.
- **"Remote Control Requested" with the PC's monitors off.** The portal
  sometimes forgets its saved permission and asks again. Accept it over
  SSH:

  ```sh
  WAYLAND_DISPLAY=wayland-1 target/release/continuum-host --press-enter
  ```

  Restarting the host many times in quick succession can make the portal
  ask again.
- **Tearing in a window:** turn on Settings → Display → Smooth
  presentation, or use full screen.
- **Scrolling too fast or the wrong way:** Settings → Input.
- **Desktop zoomed in by accident:** ⌘ reaches KDE as Meta, and Meta +
  scroll zooms. Press ⌃⌥⌘0 (Ctrl+Alt+Shift+0 on Linux).
- **A Mac host can be watched but not controlled, or shows nothing:** a
  permission is missing (Accessibility to control, Screen Recording to
  see). Settings → Hosting and the menu bar item show which, with a button
  to grant it. An ad-hoc-signed rebuild drops them; see
  [signing](#signing-the-mac-app).
- **"Malware Blocked" when opening the Mac app:** it was signed with a
  revoked certificate. Rebuild it with a valid identity or ad hoc
  (`CONTINUUM_SIGN_IDENTITY=- continuum-macos/build.sh`).
- **The host doesn't start:** open Host Log from the menu bar item (Mac)
  or the tray item (Linux).
- **Linux app: no hardware decoding,** or the stats say "+ copy": the
  stats name the decoder and whether its pictures stay on the GPU.
  `CONTINUUM_HWDEC=vulkan|cuda|vaapi` tries one in particular. A
  system-wide `LIBVA_DRIVER_NAME` makes VAAPI load that driver on every
  GPU.

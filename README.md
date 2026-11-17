# Continuum

Local-first, low-latency remote desktop. No accounts or relay servers: the
host advertises itself on the LAN, peers authenticate with pinned Noise keys,
and video goes over a custom UDP transport with Reed-Solomon FEC.

- **Host:** Wayland Linux (xdg-desktop-portal + PipeWire, VAAPI/NVENC via FFmpeg)
- **Viewer:** macOS (VideoToolbox + Metal, native AppKit input)

See [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md) for the design.

## Layout

| Path | |
|---|---|
| `crates/continuum-core` | Sans-IO protocol: wire format, Noise transport, FEC, sessions |
| `crates/continuum-host` | Host binary |
| `crates/continuum-viewer-ffi` | Viewer core as a C static library (`include/continuum.h`) + `probe` CLI |
| `viewer-macos` | Swift viewer app |

## Linux host

Requires FFmpeg ≥ 7 dev libs (with VAAPI and/or NVENC), PipeWire dev libs, and a
compositor whose portal implements **RemoteDesktop + ScreenCast** (GNOME ≥ 45,
KDE Plasma ≥ 6.1).

```sh
cargo run --release -p continuum-host -- --pair
```

The first run shows the portal's screen-share dialog. Later runs reuse the
restore token. To keep it running across logouts and reboots, install it as a
systemd user service (started with the graphical session, restarted if it
exits; it keeps the other flags you pass):

```sh
target/release/continuum-host --bitrate-mbps 20 --install-service
```

```sh
journalctl --user -u continuum-host -f
```
 `--pair` remembers new viewers, so run it once per viewer and
drop the flag afterwards. On NVIDIA it streams HEVC and recovers from loss by
reference-frame invalidation; elsewhere H.264 with intra refresh. Useful
flags: `--codec auto|hevc|h264|av1`, `--yuv444` (sharper colored text),
`--encoder hevc_vaapi`, `--bitrate-mbps 60`, `--fps 120`, `--fec 0.15`,
`--nvenc-preset 1..7` / `--aq spatial` (measured: little gain, more encode
time; see ARCHITECTURE.md), `--abr relaxed` (flaky Wi-Fi), `--min-qp`,
`--keep-vrr`, `--refine-ms 0` (no sharpening of what changed once the screen
settles), `--lossless-ms 0` (no exact-pixel tiles for still regions).

If the portal's "Remote Control Requested" dialog appears while the PC's
monitors are off (the saved permission stopped working), accept it over SSH
by pressing Enter on the host:

```sh
WAYLAND_DISPLAY=wayland-1 target/release/continuum-host --press-enter
```

### Virtual display (KDE Plasma)

On KDE the host can stream a virtual output that matches the viewer's window
size exactly and keeps working while the physical monitors are asleep or off.
KWin only lets listed programs create one, so install the grant once per
build location, then restart the host:

```sh
target/release/continuum-host --install-desktop-file
```

This writes `~/.local/share/applications/dev.continuum.host.desktop` with
`X-KDE-Wayland-Interfaces` naming this binary. The viewer then opens on
"Fit to window"; the physical monitors stay in its display picker.
`kscreen-doctor` (libkscreen) sets the output's refresh rate and scale; without
it the output runs at 60 Hz with KWin's chosen scale. While streaming it, the
desktop's windows are moved onto it, and back when you disconnect
(`--no-move-windows` to leave them). `--no-virtual-display` turns the feature
off.

## macOS viewer

Building needs libopus (`brew install opus`; the host needs `libopus` too).

```sh
viewer-macos/build.sh
open viewer-macos/Continuum.app --args 192.168.1.20:9870
```

Without an argument the app asks for an address. Hotkeys (also in the Stream
menu): ⌃⌥⌘Q quit, ⌃⌥⌘D disconnect, ⌃⌥⌘1–9 display, ⌃⌥⌘F full screen, ⌃⌥⌘L
pointer lock (relative mouse), ⌃⌥⌘S stats overlay, ⌃⌥⌘M controls, ⌃⌥⌘A mute
host audio, ⌃⌥⌘C clipboard sync (text and images, both ways), ⌃⌥⌘0 reset
the host's desktop zoom (⌘ arrives as Meta, so ⌘ + scroll zooms KDE). In full
screen the menu bar and Dock stay hidden so the top edge belongs to the stream.
Full screen is edge to edge by default, covering the notch strip on notched
MacBooks; Settings can switch to macOS full screen (its own Space).

Settings (⌘,): smooth presentation (display-synced; a little more latency),
sending system shortcuts like ⌘Tab to the host (needs Accessibility
permission), preferring the local network over a VPN such as Tailscale (on
by default), host audio and clipboard sync.

## Testing without Linux

The host also runs on macOS with a synthetic source and VideoToolbox:

```sh
cargo run --release -p continuum-host -- --source testpattern --trust-any --bind 127.0.0.1:9870
cargo run --release -p continuum-viewer-ffi --example probe -- 127.0.0.1:9870 5 /tmp/out.h265
```

On an M-series Mac at 1080p60 that loopback measures about 1.5 ms from capture
to frame received (encode included), and about 4 ms from capture to Metal present.

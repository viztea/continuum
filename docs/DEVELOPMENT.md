# Development

| Path | |
|---|---|
| `continuum-core` | Sans-IO protocol: wire format, Noise sessions, FEC, adaptive bitrate |
| `continuum-host` | Host binary: capture, encode, input, server loop |
| `continuum-viewer-ffi` | Viewer core as a C static library (`include/continuum.h`), plus the `probe` CLI |
| `continuum-desktop-macos` | Mac app (SwiftPM): viewer, and host through the bundled host binary |
| `continuum-desktop-linux` | Linux app (Rust, GPUI, Vulkan): viewer, and host through `continuum-host` |
| `docs/ARCHITECTURE.md` | Design and measurements |

```sh
cargo test --workspace
cargo fmt --all
```

`cargo fmt` uses a 2-space indent; see `rustfmt.toml`.

## End-to-end tests (Linux app)

They run in nested, virtual KWins on their own session bus, with their own
config directories, so they don't touch your desktop, its settings or a
host you run:
- **input:** typed into the app through KWin's EIS, checked in the host's
  log;
- **hosting:** pairing through a notification's button, and the tray menu
  (needs PyGObject);
- **clipboard:** both ways, between two KWins.

```sh
cargo build --release -p continuum-desktop-linux -p continuum-host
cargo build --release -p continuum-host --examples
cargo build --release -p continuum-viewer-ffi --example probe
cargo build -p continuum-host --example eis_inject
continuum-desktop-linux/tests/input_e2e.sh
continuum-desktop-linux/tests/hosting_e2e.sh
continuum-desktop-linux/tests/clipboard_e2e.sh
```

## Testing on one computer

The host streams this computer's screen, or a synthetic source with
`--source testpattern`. `probe` is a headless viewer that prints per-second
stats and can save the stream:

```sh
cargo run --release -p continuum-host -- --trust-any --no-mdns --bind 127.0.0.1:9870
cargo run --release -p continuum-viewer-ffi --example probe -- 127.0.0.1:9870 5 /tmp/out.h265
```

The probe also drives the host for input and clipboard tests
(`CONTINUUM_PROBE_WIGGLE`, `_CLICK`, `_TYPE`, `_SCROLL`, `_CLIPBOARD`,
`_CURSOR`, `_AUDIO`); see the top of `examples/probe.rs`.

## Environment variables

| Variable | Effect |
|---|---|
| `CONTINUUM_REALTIME=0\|nice` | Host and viewers: leave the threads frames pass through at normal priority; on Linux, `nice` gives them nice −10 instead of real-time scheduling |
| `CONTINUUM_TEST_DROP=every_ms:for_ms` | Viewer: drop all video for `for_ms` once per `every_ms` |
| `CONTINUUM_TRACE_PRESENT=1` | Viewer: log the present timeline every 30th frame |
| `CONTINUUM_FULLSCREEN=1` | Viewer: start in full screen |
| `CONTINUUM_HWDEC=cuda\|vaapi\|vulkan\|none` | Linux app: the decoder to use |
| `CONTINUUM_LOG_STATS=1` | Linux app: log the stats every second |
| `CONTINUUM_DEBUG_CAPTURE=<file.ppm>` | Linux app: save the stream window's presented image after 240 pictures (`CONTINUUM_DEBUG_CAPTURE_AFTER=N` changes the count) |
| `CONTINUUM_DEBUG_HUD=1` | Linux app: stats overlay on from the start |
| `CONTINUUM_DEBUG_DUMP=<file>` | Linux app: append every access unit fed to the decoder (Annex-B) |
| `CONTINUUM_DEBUG_DOWNLOAD=1` | Linux app: copy decoded pictures through system memory instead of keeping them on the GPU |
| `CONTINUUM_VULKAN_DEVICE=<name>` | Linux app: the GPU to decode and present with |
| `CONTINUUM_AUDIO_FRAMES=<n>` | Linux app: audio output frames per callback (default 240; 0 = the device's default) |
| `CONTINUUM_HOST_BIN=<path>` | Linux app: the `continuum-host` to run for hosting |
| `CONTINUUM_TESTPATTERN_FPS=<n>` | Host test pattern: draw at this rate |
| `CONTINUUM_TESTPATTERN_STILL=1` | Host test pattern: the bars stay still (lossless tiles get still areas) |
| `CONTINUUM_TESTPATTERN_AUDIO=tone\|silence` | Host test pattern: send audio (a 440 Hz tone at −20 dBFS, or silence) |
| `CONTINUUM_TESTPATTERN_CLIPBOARD=1` | Host test pattern (Linux): use this Wayland session's clipboard |
| `CONTINUUM_SIGN_IDENTITY=<identity>` | `continuum-desktop-macos/build.sh`: the code-signing identity (`-` for ad hoc) |

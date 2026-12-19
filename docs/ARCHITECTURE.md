# Continuum: architecture

A local-first, low-latency remote desktop. There's no cloud and no
accounts: hosts announce themselves on the LAN over mDNS, and the two sides
authenticate each other with pinned Noise static keys. Hosts run on Wayland
Linux or macOS; viewers are the Mac app and the Linux app.

This document describes how it works and why, with the measurements
behind the decisions. Figures come from the development machines: an
RTX 3060 PC (with a Radeon 610M iGPU) on KDE Plasma 6.8, an M5 MacBook,
and a MacBook viewer on Wi-Fi.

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

| Path | What |
|---|---|
| `continuum-core` | Sans-IO protocol: wire format, Noise session, FEC, adaptive bitrate, audio jitter buffer, clipboard transfer, input codes, clock sync. Unit-tested. |
| `continuum-host` | The host: capture (`portal` on Linux, `screen` on macOS, `testpattern`), encoders (direct NVENC, direct VideoToolbox, FFmpeg), input sinks, the server loop. |
| `continuum-viewer` | The viewer core: socket, network thread, reassembly, decryption. A C ABI (`include/continuum.h`) for the Mac app; the Linux app uses its Rust API. |
| `continuum-macos` | The Mac app (SwiftPM): VideoToolbox decode, Metal presentation, input; hosting through the bundled `continuum-host`. |
| `continuum-desktop-linux` | The Linux app (`continuum`): FFmpeg decode, Vulkan presentation, GPUI windows; hosting through `continuum-host`. |

## Latency budget

Targets on a LAN at 60–240 Hz:

| Stage | Target |
|---|---|
| Capture (DMA-BUF or IOSurface, no copy) | < 1 ms |
| Encode (hardware, no B-frames, no lookahead, 2-frame VBV) | 2–5 ms |
| Packetize, FEC, encrypt, pace | < 0.5 ms |
| Network (LAN) | 0.5–2 ms |
| Reassemble, decrypt | < 0.5 ms |
| Decode (hardware) | 1–4 ms |
| Present | ≤ 1 refresh; less in full screen |

Every video packet carries the host's capture time, and the viewer keeps an
NTP-style clock offset (ping/pong), so the stats show each stage live:
capture → received, → decoded, → presented, → on screen. The host reports
its own side about once a second (`HostStats`), so the stats also split
out what happened before the frame left it: its encoder, how long new
frames waited to be encoded, encode time and send time.

### Thread priority

The threads a frame or an input event passes through run at raised
priority (`continuum-core/src/sched.rs`): capture, encode, send, network
and input on the host; network (with decode), render and the stream
window in the Linux app. On Linux they get SCHED_FIFO 1: above every normal thread,
below PipeWire's audio threads, level with KWin's compositor (SCHED_RR 1).
A normal thread waits its turn on a busy CPU (a build, a game). Host and
app on one 12-thread CPU in a nested KWin, with 24 busy processes, capture
→ on screen compared with idle in the same run:

| Priority | p99, loaded against idle | Frames shown, loaded |
|---|---|---|
| Normal | +19 to +44 ms | 57–93% |
| nice −10 | +5 to +10 ms | all |
| SCHED_FIFO 1 | −5 to 0 ms | all |

(One more SCHED_FIFO run gave +9 ms, but decode → on screen rose as much:
the nested display's timing drifts.)

- **Where it's not allowed** (RLIMIT_RTPRIO is 0 on most distributions),
  rtkit grants SCHED_RR 1. It requires a hard RLIMIT_RTTIME of at most
  200 ms (past that, without sleeping, the kernel kills the process), so
  the soft limit is half that, and its SIGXCPU demotes the thread instead.
  Failing that, nice −10, directly or through rtkit.
- **A runaway thread** would starve normal ones on its CPU: a watchdog
  demotes a real-time thread that keeps over 90% of a CPU busy for a
  second.
- Threads and programs started from these start normal
  (SCHED_RESET_ON_FORK).

On macOS the same threads and the Mac host's capture queues get the
user-interactive QoS class instead, as the Mac app's render thread already
did: ahead of default work, and preferring Apple silicon's performance
cores, where default work can be moved to the efficiency cores under load.
Not measured yet. On both, `CONTINUUM_REALTIME=0` leaves them at their
default (the Mac app's render thread keeps its QoS).

## Protocol

### Datagrams and sessions

```
[u8 kind][...]
kind 0x01 HandshakeInit   (viewer → host)  Noise XX message 1
kind 0x02 HandshakeResp   (host → viewer)  Noise XX message 2
kind 0x03 HandshakeFinal  (viewer → host)  Noise XX message 3
kind 0x10 Data            [u64 nonce LE][AEAD ciphertext]
```

Sessions use `Noise_XX_25519_ChaChaPoly_BLAKE2s` with snow's stateless
transport: the explicit per-packet nonce tolerates loss and reordering, and
a sliding window rejects replays.

A decrypted `Data` payload starts with a message type
(`continuum-core/src/wire.rs`):

- **VideoShard:** one Reed-Solomon shard of an encoded frame part (frame id,
  part, shard index, data and parity counts, length, flags, capture time).
- **StreamConfig:** codec, size, frame rate.
- **Input:** keys (USB HID usages), buttons, absolute and relative motion,
  scrolling. Keys and buttons are reliable; motion is latest-wins.
- **ViewerSize:** the viewer's video area and scale, for the virtual
  display.
- **Audio:** a 10 ms Opus frame plus a copy of the previous one,
  unreliable and independent of video.
- **Clipboard:** reliable chunks, either direction.
- **Cursor:** `CursorShape` (reliable chunks, on change) and `CursorState`
  (visible, position).
- **Lossless tiles:** exact pixels for still regions (below).
- **HostStats:** the host's side over its last second (encoder name,
  frame rate, encode average and maximum, new-frame wait, send maximum,
  FEC share, keyframes), unreliable, about once a second, or marked idle
  while nothing is encoded. Fields are only ever added at the end, and
  decoders skip what they don't know; viewers that don't know the message
  drop it.
- Control: `KeyframeRequest`, `InvalidateFrames`, `RefreshRequest`,
  `Feedback` (loss and delay), `TargetBitrate`, `DisplayTiming`,
  `ResetZoom`, `Ping`/`Pong`, display selection.

Reliable messages carry a sequence number and are resent until acked.

### Loss recovery

1. **FEC** repairs scattered loss without a round trip: parity is 10% plus
   1.5× the smoothed loss, at least one shard, at most 40% (or `--fec` if
   higher). It can't cover Wi-Fi blackouts (see [Wi-Fi](#wi-fi)).
2. **Reference invalidation** (HEVC on direct NVENC, the default there).
   When a frame is lost, the viewer sends `InvalidateFrames { from }` and
   skips frames; the host calls `nvEncInvalidateRefFrames` for everything
   from the lost frame on and encodes the next frame at once from an older
   reference, flagged `RECOVERED`. NVENC keeps 16 references, so losses up
   to 16 frames back recover without a keyframe; older ones, or no
   recovered frame within 400 ms, fall back to one. Measured at 1440p with
   2–4 lost frames a second (`CONTINUUM_TEST_DROP=1000:30`): no decode
   errors, no keyframes, about one frame skipped per loss.
3. **Intra refresh** (H.264). The encoder repaints a band of each frame as
   intra, a full wave every 30 frames (`--refresh-period`). After a loss
   the viewer keeps decoding: the damage shows briefly and the next wave
   clears it, with no freeze and no keyframe spike. A `RefreshRequest`
   makes the host finish a wave even on a still screen; decoding still
   broken after 500 ms escalates to a keyframe.
4. **Keyframes** for everything else (VideoToolbox, VAAPI, `--recovery
   keyframe`).

VideoToolbox conceals a missing H.264 reference and keeps going, but
rejects every HEVC frame after a loss until the next keyframe (about 32
decode errors per loss). So intra refresh is H.264 only, and HEVC recovers
by never referencing a frame the viewer lacks. `--codec auto` picks HEVC
with invalidation where direct NVENC encodes, otherwise H.264 with intra
refresh (HEVC with keyframes on a Mac host).

**4:4:4** (`--yuv444`, HEVC on direct NVENC) keeps coloured and
subpixel-rendered text sharp. NVENC converts the RGB capture itself; the
Mac decodes it in hardware. Encode 1.25 ms against 0.83 ms for 4:2:0,
decode 1.3–1.9 ms against 1.0–1.4 ms.

### Pacing and sending

Frames leave in one burst where they can: a token bucket holds two frames
of the encoder's VBV at the current bitrate plus 25%, and starts full.
Datagrams go out in `sendmmsg` batches of up to 64 (Linux) from their own
thread, with two queues: video first, lossless tiles only while no video
waits. Tiles are queued by their own thread (see Lossless tiles), which
paces them and never holds up the video thread. Video stays in order and is never dropped (later frames reference
it); tiles may go out after a newer frame, which the viewer handles.
Encode done → last datagram: 1.5–2.3 ms at 20 Mbps. Before the separate
thread, a new frame could wait 181–238 ms behind a burst of tiles; after,
at most 15 ms (a connect keyframe), usually under 6.

### Adaptive bitrate

`continuum-core/src/abr.rs`, fed by the viewer's `Feedback` every 200 ms:

- **Loss** is exact and counts video only: FEC shards expected (each
  frame's data + parity, once its first shard arrives) against shards
  received. Lossless tiles are paced on top of the video and back off on
  their own loss (below); counted together, a burst of tiles on a full
  link cut the video's bitrate. Windows with fewer than 20 shards don't
  count. (Viewers before this counted every datagram from the nonces.)
- **Delay** is the lowest capture → received in the window. A standing
  queue delays every frame, one big frame only itself; the rise above the
  30-second minimum is queueing.

| Mode (`--abr`) | Congestion when | Cut |
|---|---|---|
| sensitive (default) | loss over 3% in 2 of 3 windows, or over 20 ms of queueing for 2 | ×0.7 |
| relaxed (flaky Wi-Fi) | loss over 8% in 3 of 4 windows, or over 40 ms of queueing for 3 | ×0.85 |
| off | fixed bitrate | |

A cut applies to 1.2× the rate actually sent (NVENC's CBR sends well
under target on easy content: 4.5 of 20 Mbps), bounded by half the target
and the target, at most every 400 ms, and never below max(2 Mbps,
ceiling/10). A single lossy window is a Wi-Fi blackout and is ignored.
Each calm second adds 3% of the ceiling (`--bitrate-mbps`), so recovery
from the floor takes about 20 s. Delay is ignored for 3 s after a viewer
connects (1.5 s after the encoder reopens): frames captured during setup
arrive up to 400 ms late and used to cut the bitrate to the floor on every
connect.

Direct NVENC applies the target live (`nvEncReconfigureEncoder`, no
keyframe). A QP floor (`--min-qp`, default 5) caps how big frames get,
which smooths bursts.

Not yet measured on a shaped link: `--pace-mbps` blocks the encode loop,
so it drops frames rather than delaying every packet like a real queue.

## Host

### The frame pipeline

Capture writes each display's newest frame into a `FrameSlot`
(latest-wins); the video loop encodes the newest one when its slot comes
due. Shared behaviour:

- **Rate.** Encoding is capped at `--fps`, and at the viewer's refresh:
  with capture uncapped, a 60 Hz viewer received 81–85 fps and rate control
  budgeted a quarter less per frame. The encoder's frame rate also follows
  the source (measured during motion, re-checked each second): told 144
  fps while a 60 Hz desktop sent 60, each frame got a 144th of the bitrate
  and 4.8 of 20 Mbps went out; after, 16–23 Mbps.
- **Damage.** KWin's damage rects (`SPA_META_VideoDamage`) and
  ScreenCaptureKit's dirty rects are tracked per 16 px cell and 64 px
  tile, so a clock redrawing one corner doesn't hold back the rest.
- **GPU change detection** (Linux, CUDA capture; `--no-gpu-detect` turns
  it off). KWin's blur damages whole windows, even the whole screen, when
  anything behind them changes, so damage overstates change. Each new
  frame is compared with the previous one on the GPU (`detect.rs`,
  `linux/detect.rs`: one PTX kernel, a 16×16 block per region cell, which
  also copies the frame over the reference as it goes and hashes every
  row of every 64 px tile column for scroll detection); a few KB of cells
  and ~0.5 MB of hashes come back. When it works it replaces damage for
  the encoder's change mask, refinement, the lossless tiles and the debug
  overlay (keyframes and recovery frames still encode everything). The
  first three compared frames are checked against the CPU; a mismatch or
  any CUDA error turns it off for good, back to damage and
  `--lossless-diff`. Elsewhere (macOS, non-CUDA capture) there is no
  backend: damage, checked on the CPU where it covers more than
  `--lossless-diff` of the frame.
- **Static refinement** (`--refine-ms`, default 100). Once nothing has
  changed for that long, the last frame is re-encoded twice at higher
  quality where it changed: NVENC's QP map at −12 on those blocks at twice
  the bitrate, or a whole-frame VideoToolbox pass at quality 0.95 (it takes
  no QP map; those passes share half the target bitrate). At 5 Mbps on
  2560×1440 text: 46–49 → 54–56 dB PSNR, 3–4 KiB per refinement. Scrolled
  text predicted from refined frames stays sharper too.
- **Lossless tiles** (`--lossless-ms`, default 250; viewers opt in). A 64 px
  tile still for that long is copied off the GPU and sent as exact BGR
  pixels (zstd level 1, unreliable chunks at up to twice the video
  bitrate); the viewer draws them over the video until a frame changes
  them. They're never stale: a frame that changes held tiles lists them
  (flag `TILES`), and the viewer drops them before decoding it. After a
  lost frame on an RFI stream the picture holds still, so the viewer keeps
  its tiles; the frame the host resumes at lists every tile changed since
  the loss (each tile remembers the last frame that changed it), and the
  viewer drops just those. Without that list (an older host, or other
  recovery modes) a lost frame drops all.
  A whole 2560×1440 desktop with a photo wallpaper is 2.7 MB; text and UI
  compress far better. On screen in the Mac app, the still desktop matched
  a KWin screenshot pixel for pixel.
  - *Off the encode thread.* The video thread only keeps the books
    (`tiles.rs`: which tiles are stale, held, when each changed) and picks
    a pass's tiles; the `tiles` thread reads the frame (off the GPU on
    Linux, then lets it go), compresses and queues them, paced. A pass's
    tiles count as held from the moment it starts, so a frame that changes
    one before it's sent lists it anyway (the viewer ignores a tile older
    than an invalidation), and per-tile change counters shared with the
    sender make it skip tiles changed since. Tiles that never went out
    (another viewer, an error) are stale again. With the CPU diff (no GPU
    detection) the pass still copies the frame on the video thread: it's
    the reference the next frames are compared with.
  - *Their own bandwidth.* The viewer counts tile chunks received
    (`Feedback.tile_chunks`); the host counts tile datagrams as they leave
    and compares, allowing for those still in flight (a round trip's
    worth). Over 2% lost (20 chunks or more) halves the tile rate, the
    next report is ignored, and each clean report wins back 5% (2 s from
    half to all). Video always goes first in the send queue; tiles only
    take what's spare.
  - *Moves.* Scrolled content moves the tiles that showed it instead of
    dropping them. Row hashes (per row of each 64 px tile column, from the
    GPU, or from the CPU diff's frames) of the new frame are matched
    against the previous frame's (`scroll.rs`): each column with enough
    changed rows found again `dy` rows away gives a run of rows; adjacent
    columns with the same run merge, at most one move per column. A move
    `{x, y, w, h, dy}` says rows `y..y+h` of columns `x..x+w` show what rows
    `y−dy..` showed. Both sides apply the same rule (`Move::apply`): a
    tile wholly inside the destination is kept, with its content shifted,
    if every tile its content came from was held; every other tile it
    touches is dropped. A move goes in the frame prefix (`MOVES` marker,
    before the invalidation list) only to viewers that said they can
    (`LosslessTiles.moves`), never on keyframes, recovery frames or while
    a pass is in progress, and only if it keeps something; the rest of
    the change drops tiles as before. The encoder's change mask is the
    detected change, moves or not. `--no-tile-moves` turns them off.
- **Bits where the viewer sees video.** The host knows which tiles the
  viewer draws, and the video under them is hidden. Refinement skips cells
  under held tiles (they stay dirty, so they're sharpened once their tiles
  drop). Recovery frames and refresh waves, which re-encode still regions
  and are the largest frames, use QP +10 under held tiles. A frame that
  drops tiles uses QP −6 over their whole 64 px, since the unchanged parts
  show the video again. Unmeasured so far.
- **Frame tail** (`--idle-tail-ms`, default 150). After motion stops, the
  last frame is re-encoded at the cap for a moment (tiny P-frames), so the
  viewer's pipeline doesn't go cold. Re-encodes never delay a new frame:
  new frames waited 3.8 ms on average behind them before, 0.01 ms after.
- **Nobody watching.** Without a viewer, displays are sampled every
  500 ms instead of per frame (a zero-copy import is ~2.5 ms of GPU work;
  not yet verified on a Linux host), and a Mac host stops capturing
  altogether after 5 s (WindowServer spent 26% CPU feeding an idle
  capture; restarting takes 69–113 ms).
- **Failures.** A failed encoder (sleep, GPU switch) is reopened after
  50 ms, backing off to 2 s, with a new stream config and keyframe; the
  host gives up after 5 failures in a row or 10 s without an encode.
  SIGTERM and panics exit through one path that restores VRR and moved
  windows, then calls `_exit` (CUDA and PipeWire exit handlers hung
  `systemctl stop` for 10 s). The supervisor restarts the host.
- **Encoder settings:** no B-frames, low-delay tuning, infinite GOP with
  keyframes on request, CBR with a 2-frame VBV.

### Linux: capture

- `ashpd` drives the ScreenCast and RemoteDesktop portals; the restore
  token is kept, so later runs don't ask again.
- **NVIDIA, zero-copy** (`linux/gpu.rs`). The host offers the DRM
  modifiers Vulkan can import, so KWin hands over DMA-BUFs. Each is
  imported as a `VkImage` (cached per buffer), copied into an exportable
  buffer CUDA maps, and copied into a pooled CUDA frame that NVENC encodes
  from BGR0. The CPU never touches pixels. (FFmpeg's DRM → Vulkan → CUDA
  path can't do this: its DMA-BUF frames lack exportable semaphores.) At
  4720×3840 this took encode from 36 to 9.5 ms and capture → received
  from 65 to ~22 ms.
- **Otherwise** shared-memory BGRx, copied once and encoded by FFmpeg
  (VAAPI on AMD/Intel, software last). Zero-copy DRM_PRIME → VAAPI isn't
  done.
- **Cursor** as metadata (`SPA_META_Cursor`), so it's not in the video
  (below).
- **VRR** is turned off on a streamed monitor through KScreen and restored
  afterwards (`--keep-vrr` leaves it): under VRR the capture cadence
  follows whatever is drawing.

### Linux: direct NVENC

The host drives NVENC itself (`linux/nvenc.rs`, bindings generated from
the vendored header, `libnvidia-encode` loaded at runtime), registering
the pooled CUDA frames once. FFmpeg is the fallback (`--no-direct-nvenc`).
Unlike FFmpeg's encoder it doesn't pad CBR: 9 Mbps against FFmpeg's 24 on
the same desktop.

| HEVC, 2560×1440, ultra-low-latency | Encode |
|---|---|
| P1 (default) | ~2.5 ms |
| P1 + spatial AQ | 3.1 ms |
| P3 | 3.5 ms |
| P4 | 5.4 ms |

Slower presets bought nothing measurable (PSNR within 0.02 dB on
`testsrc2` and scrolling text), and AQ only a little on motion, so both
are opt-in. Frames can travel as parts, each its own FEC block, for
sub-frame readback with `--slices`; on the RTX 3060 the first slice is
only ready when the whole frame is, so it defaults to 1.

### Linux: virtual display (KDE)

`linux/kwin.rs`. The viewer reports its video size and scale
(`ViewerSize`); the host asks KWin for a virtual output
(`zkde_screencast_unstable_v1.stream_virtual_output`) and captures it like
a monitor.

- **Size follows the stream:** KWin sizes the output to what its stream
  negotiates, so a window resize renegotiates and resizes it in place.
- **Refresh and scale:** KWin gives such outputs 60 Hz; the host sets a
  custom mode at the stream rate and the viewer's scale through
  `kscreen-doctor`.
- **Lifecycle:** listed from the start as a size-0 placeholder, created on
  the first `ViewerSize`, removed 10 s after the viewer leaves (so a
  reconnect doesn't move windows).
- **Windows** move onto it through a KWin script loaded over D-Bus, and
  back when it goes (`--no-move-windows` leaves them).
- **Input:** the pointer uses KWin's fake input, since libei's absolute
  device only has regions for outputs that existed when the session
  started.
- **Permission:** KWin only exposes these protocols to programs named by a
  `.desktop` file (`continuum-host --install-desktop-file`).

### Linux: input

- **libei** (default): the host calls the portal's `ConnectToEIS` and
  speaks EI itself (`linux/eis.rs`, with `reis`), with no D-Bus round trip
  per event. Keys and buttons as evdev codes, relative and absolute motion
  (absolute in global logical coordinates, from the EIS regions), smooth
  scrolling in pixels and wheels in notches (120 each), each event its own
  frame.
- **Never both:** once `ConnectToEIS` succeeds, the portal refuses its
  `Notify*` calls for that session, so events EIS can't take are dropped
  rather than sent that way. Without EIS (`--no-libei`), every event is a
  portal D-Bus call.
- Mouse wheels go in whole notches: as high-resolution fractions, some
  apps counted each step as a notch.

### Linux: audio and clipboard

- **Audio:** a PipeWire stream on the default output's monitor, 48 kHz
  stereo, 10 ms quantum, Opus in restricted low-delay mode at 128 kbps
  (`--audio-kbps`). Paused while no viewer listens.
- **Clipboard:** `ext_data_control_v1` (KWin 6.3+, wlroots), read when the
  selection changes and taken to serve what the viewer sends. It needs no
  portal session or dialog, which matters with the screen off.

### macOS host

`continuum-host/src/macos/`, on the objc2 framework crates. The
server loop is the Linux one.

- **Capture:** one ScreenCaptureKit stream per display at its native pixel
  size, BGRA, cursor excluded; each frame's IOSurface goes into the slot
  without a copy. Idle frames aren't published. The capture time is SCK's
  display time, so "capture → received" includes SCK's own delay. Sleeping
  displays are woken, kept awake while someone watches, and their streams
  restarted.
- **Encode** (`vt.rs`): VideoToolbox directly, hardware only, HEVC Main
  (H.264 with `--codec h264`), real time, no reordering, keyframes on
  request. Measured at 2560×1664 on an M5:

  | Setup | Encode | Capture → received |
  |---|---|---|
  | Low-latency rate control, capture surface directly | 12.6 ms | ~13 ms |
  | Standard rate control, capture surface directly | 9–12 ms | 11–15 ms |
  | **Default:** BGRA → 4:2:0 on the GPU, then encode | 9.2 ms | 9.3 ms |
  | `--capture-yuv`: SCK delivers 4:2:0 | 7.3 ms | 7.6 ms |

  Whatever reads a fresh SCK surface first pays ~4 ms (it waits for the
  compositor's GPU work), so the default converts into the encoder's own
  pool on the GPU. `--capture-yuv` saves 1.9 ms but gives up lossless
  tiles, which need exact BGRA.
- **Rate control: constant quality, steered.** VideoToolbox's bitrate
  modes leave desktop video soft (2.3–6.1 Mbps of a 20 Mbps budget, PSNR
  46–49 dB). `Quality` ignores the target, so a loop steers it: it starts
  at 0.95 and drops while the output is over target, climbs slowly while
  under, within 0.3–0.95; keyframes at most 0.75. Measured: 5.4 Mbps at
  55.4–55.7 dB on the same test, and on detailed content 19.5 of 20 Mbps.
  The low-latency rate control (`--vt-low-latency`) costs ~10 ms per frame
  and drops frames, so it's opt-in.
- **Colour:** the host strips SCK's colour tags and sets only the BT.709
  matrix. VideoToolbox had colour-matched sRGB into BT.709, leaving video
  4–14 levels off from the lossless tiles drawn over it; now within ±1.
- **Input:** `CGEventPost` at the HID tap, with modifier flags on every
  event, click counts for double-clicks, drags while a button is held.
  Needs Accessibility.
- **Cursor:** captured without; a thread sends the position every 4 ms and
  the current cursor's image every 33 ms (deduplicated).
- **Audio and clipboard:** SCK's system audio into the same Opus path;
  `NSPasteboard` polled every 250 ms (text, or images as PNG).
- **In the Mac app:** `HostService` runs the bundled host as a child (so
  it shares the app's permissions), restarts it with backoff, maps
  Settings to flags (applied once no viewer is connected), and reads its
  state from its log. Pairing is the host's `--pair`.

### AV1

AV1 passes through the core as OBUs. The development GPU has no AV1
encoder, so the host uses `libsvtav1` with
`pred-struct=1:irefresh-type=2:rtc=1`: low-delay prediction (SVT-AV1 4.x
refuses capped rate control without it), closed-GOP keyframes (its
forward keyframes force 4 hierarchical levels, which low-delay CBR can't
do, and the encoder stalled after the first one) and real-time mode
(1.7 ms less). At 1080p144: 5.2 ms capture → delivered, mostly the
software encode.

## Shared viewer parts

- **Cursor.** The host's cursor never travels in the video: the viewer
  draws the host's cursor image locally, at the remote screen's scale, so
  the pointer moves with no network latency and only clicks round-trip.
- **Audio** (`continuum-core/src/audio.rs`): late packets are dropped,
  lost ones restored from the next packet's copy, and up to 30 ms
  concealed with Opus PLC. The jitter buffer starts at 20 ms, deepens 5 ms
  per underrun (not for blackouts), shrinks after 8 calm seconds, and
  drops audio rather than drift more than 30 ms over target. Audio and
  video each run at minimum latency, with no lip-sync.
- **Clipboard** (`continuum-core/src/clipboard.rs`): text up to 512 KiB
  and images as PNG up to 16 MiB, in reliable 1200-byte chunks with at
  most 256 unacked; a newer copy cancels one in flight. Only changes made
  during the session sync. Fingerprints stop echoes; items marked
  concealed or transient (password managers) aren't sent.
- **Preferring the LAN.** A name that resolves to both a Tailscale and a
  LAN address is dialled on the LAN; one that resolves only to Tailscale is
  matched to the mDNS host with the same pinned key. Hosts don't advertise
  on VPN interfaces. The Mac host registers through mDNSResponder, which
  withdraws the service however the process exits (its own responder left
  stale records, so each restart became "name-2", "name-3").

## The Mac app

- **Decode:** VideoToolbox to NV12 in the stream's range; the Metal shader
  converts with the frame's matrix.
- **Colour:** the layer is tagged sRGB, which is what desktop pixels are.
  Tagged BT.709, a grey ramp came out up to 12 levels dark; tagged sRGB,
  exact.
- **Scaling:** frames up to 16 px smaller than the drawable are drawn 1:1
  rather than stretched (the virtual display rounds its width to a
  multiple of 8).
- **Presentation** runs on its own thread, latest-wins, with
  `displaySyncEnabled = false`; "Smooth presentation" turns display sync
  on. Decoded → shown, at a steady 60 fps:

  | | Immediate | Smooth |
  |---|---|---|
  | Window | 62–68 ms | 25–60 ms |
  | Full screen | **7.7–8.2 ms** (p95 10) | 52–56 ms |

  In a window, `nextDrawable()` blocks up to a refresh and about three
  refreshes pass from commit to glass. In full screen with immediate
  presentation macOS skips compositing, so full screen always presents
  immediately. A `CAMetalDisplayLink` didn't help (59 ms against 31).
- **Full screen** is edge to edge by default (borderless, over the notch
  strip, menu bar and Dock hidden); "Use macOS full screen" gives a
  native Space instead.
- **Input:** mouse coalescing is off while streaming (AppKit merged moves
  to the refresh, ~8 ms). Trackpad deltas are reshaped (macOS already
  accelerates them and KDE apps add their own gain): acceleration curve
  and speed are settings. An opt-in `CGEvent` tap sends ⌘Tab and other
  system shortcuts to the host.
- **Refresh:** a display link pins ProMotion panels at their maximum while
  streaming.
- **Tile moves** (scrolling): the overlay texture's rows are shifted on
  the GPU (two blits through a scratch texture, on the render queue,
  waited on before later tile uploads) and the tile mask rebuilt: kept
  tiles marked drawn, dropped ones cleared. `CONTINUUM_TILE_MOVES=0` stops
  advertising them.

### Wi-Fi

AWDL (AirDrop, Continuity) takes the radio off-channel: 50–100 ms of
nothing every ~500 ms while active, which no FEC covers. Use Ethernet, or
`sudo ifconfig awdl0 down` while streaming.

## The Linux app

`continuum-desktop-linux` builds `continuum`, a Wayland app that views and hosts, aimed
at KDE Plasma.

| Part | Choice | Why |
|---|---|---|
| Viewer core | `continuum-viewer` as a Rust crate | Its Rust API directly, no C ABI |
| Windows | GPUI with gpui-kit | Runs with no window (hosting in the tray) and reopens windows on demand; Apache-2.0 |
| Stream window | `smithay-client-toolkit`, its own connection and thread | relative-pointer, pointer-constraints, shortcuts-inhibit, cursor-shape, fractional-scale, viewporter, presentation-time |
| Decode | FFmpeg: Vulkan Video, NVDEC, VAAPI, software | Pictures stay on the GPU |
| Presentation | Vulkan (`ash`) on the window's surface, on FFmpeg's device | MAILBOX in a window, IMMEDIATE in full screen |
| Audio | `cpal` | 240-frame callbacks: 9.5–11 ms to playback against 22–24 ms with the default 512 |
| Clipboard | `arboard` with data-control | Works without focus |
| Discovery | `mdns-sd` | |
| Tray | `ksni` | Plasma's tray speaks StatusNotifierItem |

### Threads

- **UI (main):** GPUI. App logic is a global (`ui::Core`); what windows
  show is an entity (`ui::Model`) they observe; other threads post
  messages to it.
- **Network** (the core's): reassembly and decode; the picture goes to the
  render thread's latest-wins slot. It, the render and the window thread
  run at [real-time priority](#thread-priority).
- **Render:** owns all Vulkan state; uploads or samples the picture, draws,
  presents, one frame in flight.
- **Window:** its own Wayland connection; input goes straight to the
  client from here, and the overlays are drawn here, so hit areas match
  what's on screen.
- **Audio, clipboard:** a thread each.

### Decode

- **Vulkan Video, zero-copy** (`stream/gpu.rs`). FFmpeg creates the Vulkan
  device on the discrete GPU, with the surface and swapchain extensions
  added, and the renderer adopts it. The decoder decodes into images the
  renderer samples where they are: plane views on FFmpeg's multi-planar
  images, its timeline semaphores waited on and signalled under its frame
  lock, its queues used through its `lock_queue`.
- **NVDEC and VAAPI** hand their pictures to that GPU too
  (`decode::Interop`). NVDEC's CUDA device is derived from FFmpeg's Vulkan
  device and CUDA copies each picture into a pool of Vulkan images; VAAPI
  opens on the GPU's render node and each surface is mapped into Vulkan as
  a DMA-BUF. Two catches: FFmpeg 9 reports success deriving CUDA from a
  non-NVIDIA Vulkan device (the context is then unusable), so it's only
  tried on NVIDIA; and nvidia-vaapi-driver's surfaces took longer to map
  than to copy, so VAAPI on NVIDIA copies.
- **Otherwise** pictures are copied to system memory and uploaded, with
  FFmpeg's line size as `bufferRowLength`. NV12, I420 and I444 are drawn.
- **Fallback chain.** A decoder that can't decode the stream (FFmpeg takes
  its hardware format back when setup fails) hands the same keyframe to
  the next: Vulkan, NVDEC or VAAPI (NVIDIA first on NVIDIA), software. Before,
  that case decoded in software, and AV1 not at all (FFmpeg's hardware
  AV1 decoder has no software path). Verified with `RADV_DEBUG=novideo`.
- **Only the picture is drawn.** Pools have the coded size (1080p H.264
  decodes into 1088 rows); the shader scales to the picture and keeps each
  plane within its last real texel. Sampling the whole image had squeezed
  the picture by 8 rows and set the lossless tiles out of line.
- **Vulkan objects are made once,** as the home window opens, on a
  background thread: the loader crashed when two threads created
  instances at once (ours and GPUI's wgpu, or ours and FFmpeg's), and
  GPUI makes its one instance with its first window. Making them early
  also took a click on a host to the first picture from 549 ms to
  174–267 ms.
- **Errors:** an intra-refresh stream keeps decoding for 500 ms after a
  failure before asking for a keyframe; other streams ask at once, at most
  every 100 ms.

Decoders against each other (loopback, test pattern at 1080p, H.264; the
nested KWin at 60 Hz, so ~67 fps; "+ copy" through system memory):

| Decoder | Decode call | Capture → presented |
|---|---|---|
| Vulkan Video | 0.1 ms (queued) | 8.2 ms |
| NVDEC, copied on the GPU | 1.4 ms | 9.3 ms |
| NVDEC + copy | 1.9 ms | 10.2 ms |
| VAAPI (610M), mapped | 2.0 ms | 10.1 ms |
| VAAPI (610M) + copy | 3.4 ms | 11.7 ms |

HEVC showed the same order. At 144 fps on the desktop, Vulkan Video
presented 0.3–0.5 ms after the frame was complete (4.9 ms capture →
presented).

### Presentation

- One triangle with the viewport on the video's fitted rectangle; the bars
  are the clear colour. Fractional scaling: the swapchain is in real
  pixels, mapped onto the window with a viewport.
- **Lossless tiles** are a BGRA image at the stream's size, mixed over the
  video. Each sample stays within its own tile: scaled, the linear filter
  blended in the neighbour and drew a dark line along tile edges. Tile
  moves (scrolling) aren't implemented here: the app doesn't advertise
  them, so the host drops scrolled tiles for it as before.
- **The host's cursor** is our cursor surface (its premultiplied BGRA is
  exactly an shm ARGB8888 buffer), scaled like the video.
- **The stats panel** (Ctrl+Alt+Shift+S) shows three headline figures
  (frame rate, bitrate against the target, capture to screen), then where
  the time goes from capture to screen: host wait and encode from the
  host's reports, then network, decode and draw, and display, each the
  difference of the averages around it (so never below zero, and
  approximate). Then a minute of latency, scaled to the usual values
  with spikes clipped and the true peak labelled, and leaving out the
  first two seconds of a connection. Then the details. It's drawn again
  only for a new second of stats, a move out from under the controls, or
  a new scale or look.
- **On-screen time** comes from `wp_presentation` feedback. At 1080p144,
  decoded → shown:

  | Where | Present mode | Decoded → shown | Capture → shown |
  |---|---|---|---|
  | Window, 4K 60 Hz | MAILBOX | 14.0 ms | 17.8 ms |
  | Window, 4K 60 Hz | FIFO (Smooth presentation) | 36.2 ms | 40.1 ms |
  | Full screen, 1440p 144 Hz | MAILBOX | 11.2 ms | 15.1 ms |
  | Full screen, 1440p 144 Hz | IMMEDIATE | **2.3 ms** | 6.3 ms |

  So full screen presents IMMEDIATE by default: KWin then scans our buffer
  out and flips each frame as it arrives. In a window IMMEDIATE changes
  nothing (KWin composites either way). The Vulkan driver adds the tearing
  hint itself; adding our own is a protocol error that closed the window.
- **Frame timing** (experimental): the window reports the display's
  refresh and capture → decoded, so the host sends each refresh the
  newest frame that makes it.

### Input and the window

- Keys: evdev codes to HID usages (the table is shared with the host),
  no repeats (the host repeats). Local shortcuts are Ctrl+Alt+Shift + key,
  and their releases stay local too.
- Pointer: absolute positions on the video rectangle; pointer lock with
  `zwp_locked_pointer_v1`, relative deltas unscaled. Wheels in notches,
  touchpads in pixels. "Send system shortcuts" inhibits the compositor's
  shortcuts while the window has focus.
- **Keeping the window's shape:** xdg-shell has no aspect hint, but a
  client picks its own size, so each proposed size is reshaped to the
  video's aspect. The leading side is the one that changed most since the
  compositor's previous proposal (KWin bases every proposal in a drag on
  the size when it began; comparing with our own size made the sides take
  turns).
- **Reconnecting:** a stream that stops after being admitted (5 s without
  packets, or the host closing) keeps its window and last picture and
  connects again after 1, 2, 4 and 8 s.

### The desktop's look

The app looks like a KDE application (`look.rs`, `ui/theme.rs`):

- `kdeglobals` gives the colour scheme's sets (Window, View, Button,
  Selection, Tooltip, Header), the accent colour, the UI and fixed-width
  fonts and the icon theme; without a scheme, Breeze Light, or Dark when
  the portal prefers it. Its modification time is checked every 2 s, so a
  theme change reaches open windows.
- The palette maps onto gpui-kit's theme: pages on the Window colours,
  lists and setting groups on View, selections in the Selection colours,
  frames at a fifth of the text colour.
- Icons come from the icon theme, the themes it inherits, Breeze and
  hicolor. Tinted toolbar icons must be one-colour SVGs, so a theme's
  colour version (kora draws some action icons in colour) is passed over;
  plain names come before `-symbolic` (kora's `application-menu-symbolic`
  is a gear). List icons are drawn in colour at the nearest size at or
  above (Breeze's `computer` is one colour up to 24 px).
- The stream overlays (controls bar, stats, notices) are rasterized on the
  CPU (fontdue, resvg) in the same palette, fonts and icons.

### Hosting

`host_service.rs`, like the Mac app's:

- With hosting on, `continuum-host` runs as a child (from
  `CONTINUUM_HOST_BIN`, next to `continuum`, or on `PATH`), restarted with
  backoff; Settings changes apply once no viewer is connected. Its log
  lines drive the state.
- A `continuum-host` systemd user service, if active, stays this PC's
  host: the app follows its journal instead of starting another.
- A tray item shows status and viewers, Accept New Viewers, the
  fingerprint and address, the log, and a Stream menu while streaming.
  Notifications announce viewers and refusals, the latter with an
  "Accept new viewers" button. Open at login is an XDG autostart entry.
- One app per user (a lock file): a second would start a second host on
  the same port.

## Trust model

- Each side has a long-lived X25519 key: `host.key` on hosts, `viewer.key`
  on viewers, in `~/.config/continuum/` (Linux) or
  `~/Library/Application Support/continuum/` (macOS).
- Viewers pin a host's key on first connect (`known_hosts`) and refuse a
  changed one.
- Hosts accept only paired viewers (`viewers`). `--pair` (the apps'
  "Accept new viewers") pairs the next viewer that connects;
  `--trust-any` accepts everyone, for testing.

## Testing

Unit tests cover the protocol. The Linux app's end-to-end tests run
nested, virtual KWins on their own session bus, inject input through
KWin's EIS, and check the host's log, the clipboard and the hosting flow
([Development](DEVELOPMENT.md)). Two lessons from them:

- A nested KWin reads and rewrites its output layout, `kwinrc` and
  shortcuts in `XDG_CONFIG_HOME` on exit, so each test gives every XDG
  directory a scratch path.
- Services a test's bus starts (xdg-desktop-portal, ksecretd) outlive it,
  so each test ends whatever still runs with its settings.

`probe` is a headless viewer for the rest: per-second stats, saving the
stream, and driving input and clipboard tests.

## Open

- **Mac host:** no virtual display; several displays at once untested;
  display changes need a restart; no input at the login window (macOS
  blocks it); refinement is whole-frame.
- **KDE virtual display:** powering the physical monitors off while
  streaming (KWin wakes them on input); GNOME and wlroots equivalents.
- **Linux host on AMD/Intel:** zero-copy DRM_PRIME → VAAPI.
- **Adaptive bitrate** on a shaped link; first-frame-after-idle latency.
- **Linux app:** decoded frames on their own plane in full screen would
  skip our render pass too (~0.3 ms).

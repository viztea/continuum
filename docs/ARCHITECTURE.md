# Continuum — architecture

Local-first, ultra-low-latency remote desktop. No cloud, no accounts: hosts are
discovered on the LAN over mDNS and peers authenticate each other with pinned
Noise static keys.

Targets: **host on Wayland Linux or macOS**, **viewer on macOS or Wayland
Linux**.

```
 HOST (Linux/Wayland)                                   VIEWER (macOS)
 ┌──────────────────────────────┐                       ┌──────────────────────────────┐
 │ xdg-desktop-portal ScreenCast│                       │ Swift app (AppKit)           │
 │   └─ PipeWire stream (DMABUF)│                       │   ├─ VTDecompressionSession  │
 │ FFmpeg encoder               │   UDP (Noise AEAD)    │   ├─ CAMetalLayer (no vsync) │
 │   VAAPI zero-copy / NVENC /  │ ────── video ───────▶ │   └─ NSEvent input capture   │
 │   software fallback          │ ◀───── input ──────── │ libcontinuum_viewer (Rust)   │
 │ Input injection              │ ◀──── feedback ─────  │   reassembly + FEC + crypto  │
 │   libei (RemoteDesktop) /    │                       │                              │
 │   uinput fallback            │                       │                              │
 └──────────────────────────────┘                       └──────────────────────────────┘
```

## Crates

| Path | What |
|---|---|
| `crates/continuum-core` | Sans-IO protocol: wire format, Noise session, FEC fragmenter/reassembler, input keycodes, clock sync. Pure Rust, fully unit-tested. |
| `crates/continuum-host` | Host binary. Capture sources (`testpattern`, `portal` on Linux, `screen` on macOS), encoders (direct NVENC, direct VideoToolbox, FFmpeg), input sinks, UDP server. |
| `crates/continuum-viewer-ffi` | `staticlib` exposing a C ABI (`include/continuum.h`) to the Swift viewer. Owns the socket + network thread. |
| `apps/macos/` | SwiftPM Mac app: decode, render, input capture; hosting through the bundled `continuum-host`. |
| `apps/linux/` | Rust Linux app (`continuum`): FFmpeg decode, Vulkan presentation on a Wayland surface, input; hosting through `continuum-host`. See [Linux app](#linux-app). |

## Latency budget (target, 60–240 Hz LAN)

| Stage | Target |
|---|---|
| Capture (PipeWire DMABUF, no copy) | < 1 ms |
| Encode (hardware, no B-frames, no lookahead, 1-frame VBV) | 2–5 ms |
| Packetize + FEC + encrypt | < 0.5 ms |
| Network (LAN) | 0.5–2 ms |
| Reassemble + decrypt | < 0.5 ms |
| Decode (VideoToolbox, real-time) | 2–4 ms |
| Present (Metal, `displaySyncEnabled = false`) | ≤ 1 refresh |

Every video packet carries the host capture timestamp; the viewer runs an
NTP-style ping exchange to estimate clock offset so glass-to-glass components
can be measured live.

## Wire protocol

Every UDP datagram:

```
[u8 kind][...]
kind 0x01 HandshakeInit   (viewer → host)  Noise XX msg 1
kind 0x02 HandshakeResp   (host → viewer)  Noise XX msg 2
kind 0x03 HandshakeFinal  (viewer → host)  Noise XX msg 3
kind 0x10 Data            [u64 nonce LE][AEAD ciphertext]
```

Noise pattern `Noise_XX_25519_ChaChaPoly_BLAKE2s`. Transport uses snow's
*stateless* transport so the explicit per-packet nonce tolerates loss and
reordering; a sliding replay window rejects duplicates.

Decrypted `Data` payload starts with a `u8` message type — see
`continuum-core/src/wire.rs`. Main messages:

- **VideoShard** — one Reed-Solomon shard of an encoded frame (frame id, shard
  index, data/parity shard counts, frame length, flags, capture timestamp).
  Shards are paced over a fraction of the frame interval to avoid bursting the
  NIC/AP queue.
- **StreamConfig** — codec, resolution, frame rate (reliable).
- **Input** — keyboard (USB HID usage codes), mouse buttons, absolute/relative
  motion, scroll. Keys/buttons are reliable; motion is latest-wins.
- **ViewerSize** — the viewer's video area in pixels plus backing scale
  (reliable), for the virtual display.
- **Audio** — one 10 ms Opus frame plus a copy of the previous frame
  (unreliable, separate from video). **Audio { enabled }** (reliable) mutes it.
- **Clipboard** — clipboard contents in reliable chunks, either direction;
  **ClipboardSync { enabled }** turns it off for a session.
- **ResetZoom** — undo KWin's desktop zoom (⌘ arrives as Meta, so ⌘ + scroll
  zooms KDE).
- **KeyframeRequest**, **Feedback** (loss/jitter stats → host adapts bitrate
  and FEC ratio), **Ping/Pong** (RTT + clock offset).

Reliable control messages carry a sequence number and are retransmitted until
acked.

### Loss handling

1. FEC recovers scattered loss without retransmit (parity ratio default 10%,
   min 1 shard). It can't help with Wi-Fi blackouts (see below).
2. **Reference-frame invalidation (default: HEVC on direct NVENC):** frames
   carry `frame_flags::INVALIDATE`. When a frame is lost, the viewer sends
   `InvalidateFrames { from }` and skips frames. The host calls
   `nvEncInvalidateRefFrames` for every frame from the lost one up to the last
   one encoded. It then encodes the next frame at once, even on a static
   screen, from an older reference the viewer still has, and flags it
   `RECOVERED`. The viewer resumes at the first `RECOVERED` frame newer than
   the loss. NVENC keeps a 16-frame DPB, so losses up to 16 frames back
   recover without a keyframe. Older losses, or no recovered frame within
   400 ms, fall back to a keyframe.
   Measured on 1440p and portrait streams with `CONTINUUM_TEST_DROP=1000:30`
   (2–4 lost frames/s): 0 VideoToolbox decode errors, 0 keyframes, and about
   one frame skipped per loss (RTT + one frame interval).
3. **Intra refresh (H.264, e.g. FFmpeg encoders):** the encoder repaints a band of each
   frame as intra, so a full wave completes every `--refresh-period` frames
   (default 30). Frames carry `frame_flags::REFRESH`. After a lost frame the
   viewer keeps decoding: the damage is visible briefly and the next wave
   clears it, with no freeze and no keyframe spike. The viewer sends a soft
   `RefreshRequest`, and the host then guarantees a full wave, re-encoding the
   last frame if the screen is static. If decoding stays broken for more than
   500 ms, the viewer escalates to a keyframe request. Encoders: NVENC, x264,
   x265.
4. **Keyframe recovery** (HEVC without direct NVENC, VideoToolbox/VAAPI encoders, or
   `--recovery keyframe`): the viewer stops feeding the decoder and requests
   an IDR, and decoding resumes at the next keyframe.

Why HEVC needs invalidation: VideoToolbox conceals missing references in
H.264 and keeps decoding, but rejects every HEVC frame after a loss until the
next IDR (measured: ~32 decode errors per loss). So intra refresh is
H.264-only, and HEVC recovers by never referencing a frame the viewer lacks.
`--codec auto` / `--recovery auto` pick HEVC + invalidation when direct NVENC
will encode, otherwise H.264 + intra refresh.

**4:4:4** (`--yuv444`, HEVC on direct NVENC): Range Extensions profile with
full-resolution chroma, for sharp colored and subpixel-rendered text. NVENC
converts the RGB capture itself. The viewer detects the profile in the SPS
and has VideoToolbox output biplanar 4:4:4, which it decodes in hardware on
Apple silicon. Measured at 2560×1440 and 792×1414 with invalidation and
drops: 0 decode errors; encode 1.25 ms (vs 0.83 ms for 4:2:0), decode
1.3–1.9 ms (vs 1.0–1.4 ms).

`CONTINUUM_TEST_DROP=<every_ms>:<for_ms>` on the viewer drops all video for
`for_ms` once per `every_ms`, for testing recovery.

## Adaptive bitrate

`continuum-core/src/abr.rs` (`RateController`), fed by the viewer's
`Feedback` every 200 ms:

- **Loss** comes from transport nonces. The host's nonces count up by one
  per datagram, so `1 − received / nonce span` is exact datagram loss,
  covering video, audio and control alike.
- **Delay** is the lowest capture → frame received in the window. A
  standing queue (a router or Wi-Fi queue) delays every frame, while one big
  frame (a keyframe, a display switch) only delays itself. Its rise above
  the 30 s minimum is queueing.

Congestion is loss above 3% in two of the last three windows, or more than
20 ms of queueing for two windows in a row. Then the target drops to 0.7×
a base: 1.2× the rate actually sent, but no less than half the target and no
more than the target (at most every 400 ms, never below max(2 Mbps,
ceiling/10)). Cuts follow the real rate because NVENC's CBR sends well under
target on easy content (measured: 4.5 Mbps at a 20 Mbps target), so cutting
the target alone often changes nothing. The half-target floor stops an idle
desktop, which sends almost nothing, from collapsing to the floor on one
burst. Measured: the target held 20 Mbps through display switches on an
idle desktop. A
single lossy window is a Wi-Fi blackout (AWDL, a scan): it's ignored, and it
doesn't feed the FEC estimate either. After each calm second the target
climbs 3% of the ceiling, so recovery from the floor takes about 20 s.
`--bitrate-mbps` is the ceiling. Loss is reported only for windows with at
least 20 datagrams.

Measured (Wi-Fi, `testsrc2` on the virtual display, 20 Mbps ceiling):

- **Host pacing capped at 3 Mbps**, with the earlier mean-delay signal: a
  sawtooth. The target probes up until real traffic reaches the cap,
  queueing peaks at ~25 ms, and the target cuts back, about every 7 s. The
  viewer held 62–74 fps with 0 decode errors. `--pace-mbps` isn't a faithful
  stand-in for a network bottleneck, though. It blocks the encode loop, so
  the overload shows up as dropped frames rather than as delay on every
  frame, and the minimum-delay signal doesn't react to it. A real network
  queue delays every packet. Not yet measured on a shaped link (that needs
  root for `tc`).
- **No cap:** 0 changes in a minute; the target stays at 20 Mbps (9.6 Mbps
  actually encoded).

**Sensitivity** (`--abr sensitive|relaxed|off`):

| Mode | Congestion when | Cut |
|---|---|---|
| Sensitive (default) | loss over 3% in 2 of the last 3 windows, or more than 20 ms of queueing for 2 windows | ×0.7 |
| Relaxed (flaky Wi-Fi) | loss over 8% in 3 of the last 4 windows, or more than 40 ms of queueing for 3 windows | ×0.85 |
| Off | fixed bitrate | — |

Direct NVENC applies the target with `nvEncReconfigureEncoder` (no IDR, VBV
resized to match). A **QP floor** (`--min-qp`, default 5 as in Parsec's
"lowest latency"; 0 = none) caps how big frames can get, which smooths
bursts. It lives in the stored config, so reconfiguring keeps it. Measured
with spatial AQ + 4:4:4 + invalidation under 30 ms/s of drops: 144 fps,
0 keyframes, average QP 17. FFmpeg encoders keep the fixed bitrate. FEC parity is
10% + 1.5× the smoothed loss, capped at 40% (or `--fec`, if higher). The
host logs every change. The viewer shows the target in the HUD and the stats
overlay (`TargetBitrate`, sent on change and every 2 s).

## Capture & encode on Wayland

- `ashpd` drives the ScreenCast portal (+ RemoteDesktop for input) and returns a
  PipeWire fd/node; the restore token is persisted so re-connects don't prompt.
- **NVIDIA (zero-copy, implemented):** we advertise the DRM modifiers the
  Vulkan driver can import, so the compositor hands us DMA-BUFs. On the
  PipeWire thread each buffer is imported as a `VkImage` (cached per buffer),
  copied into an exportable `VkBuffer` that CUDA maps through external memory,
  then `cuMemcpy2D`'d into a pooled CUDA frame. NVENC takes those BGR0 frames
  directly and converts to YUV itself. The CPU never touches pixels. See
  `crates/continuum-host/src/linux/gpu.rs`. FFmpeg's own DRM→Vulkan→CUDA path
  doesn't work here: DMA-BUF-mapped frames lack exportable semaphores.
- **Fallback:** shared-memory BGRx copied once into the frame slot. It's used if
  zero-copy init or the first imports fail, or with `--no-zero-copy`.
- **No viewer, no full-rate import** (not yet verified on a Linux host: written
  on a Mac without a Linux toolchain). While no viewer is connected,
  `FrameSlot::wants` treats every display as a standby display: one import
  (or shared-memory copy) per 500 ms instead of one per buffer. A zero-copy
  import is ~2.5 ms of GPU work, so a screen animating at 144 Hz cost ~360 ms
  of GPU time a second with nobody watching; now ~5 ms. The server sets the
  state (`FrameSlot::set_watched`) when the first viewer connects and the
  last one leaves. Skipped buffers are still dequeued and returned at once,
  and their damage still accumulates, so the next imported frame carries all
  change since the last one. A connecting viewer wakes the server, which
  sends the last imported frame as its keyframe at once; the next buffer is
  imported in full. The PipeWire streams themselves keep running (no
  `pw_stream_set_active`), so the portal session and restore token are
  untouched. Limitation, shared with standby displays: KWin sends buffers
  only on damage, so a change within 500 ms of the last import that's
  followed by a still screen is never imported, and a viewer connecting
  later sees the screen as of that import until something changes.
- **TODO (AMD/Intel):** `DRM_PRIME` → `VAAPI` mapping + `scale_vaapi` to NV12.
- **Damage and static refinement** (`--refine-ms`, default 100; 0 = off):
  the host asks PipeWire for KWin's damage rects (`SPA_META_VideoDamage`,
  up to 15 per buffer or their bounding box) and keeps everything that
  changed since the last refinement on a 16 px grid. Rects from buffers
  that weren't encoded are carried into the next frame, and switching
  displays counts as a full change. Once nothing has changed for 100 ms,
  the last frame is re-encoded twice with NVENC's per-block QP map
  (`qpMapMode` DELTA; 32 px HEVC CTBs, 16 px H.264 macroblocks) at
  `--refine-delta` (−12) on that area, at `--refine-boost` (2×) the bitrate.
  No refinement for 2 s after adaptive bitrate cuts, and any new change cuts
  it short. Measured at 5 Mbps on a 2560×1440 virtual display (a text
  window scrolled in 12 px bursts, then held still, scored against mpv's
  own screenshot): settled text 46–49 dB → 54–56 dB PSNR, 3–4 KiB per
  refinement. At 20 Mbps, 51–53 → 56–58 dB. Without it the tail doesn't
  sharpen anything: CBR fills each tail frame but PSNR stays flat. Because
  scrolled content is predicted from refined frames, text also stays
  sharper while scrolling. The QP map works with spatial AQ and 4:4:4
  (measured at 5 Mbps: 46–49 dB → 52–55 dB within each still period).
  `--damage-qp CHANGED,UNCHANGED` also shifts QP
  toward changed blocks on every frame; with `-4,4` it scored 1.5–3.5 dB
  *below* refinement alone, so it's off.
- **Settling is per region.** Refinement and lossless tiles each track when
  every 16 px cell / 64 px tile last changed, so a clock, spinner or system
  monitor redrawing one corner doesn't hold back the rest of the screen
  (measured: a 1% area redrawn 15×/s had stopped both for half a run).
- **Lossless tiles** (`--lossless-ms`, default 250; 0 = off; viewers opt in
  with `LosslessTiles`, the Mac app's "Exact pixels when the screen is
  still"): once a 64 px tile has been still that long, the host copies the
  frame off the GPU (one `cuMemcpy2D`, ~1–2 ms at 1440p) and sends the
  tile's exact BGR pixels, zstd level 1, in unreliable 1200-byte chunks
  paced at `--lossless-rate` (2×) the video bitrate, skipped for 2 s after
  adaptive bitrate cuts. The viewer draws them over the video (Metal overlay
  texture plus a per-tile mask) until a frame changes them.
  - **Never stale:** a frame that changes tiles the viewer holds starts with
    their list (frame flag `TILES`: `u16` count, then column/row bytes;
    `0xFFFF` = all), so the viewer drops them before decoding it. Tiles carry
    the frame whose content they match and are ignored if a later frame
    changed them. A lost frame drops every tile (and the host invalidates
    all on recovery or keyframes). A frame with unknown damage is compared
    with the last copied frame on the host, so only tiles that really
    differ are re-sent; before the first pass, with the first such frame
    (counting every frame as changing everything meant that while anything
    moved, no tile was ever still long enough for a first pass: the test
    pattern never got one).
  - **Cost:** a whole 2560×1440 desktop with a photo wallpaper was 2.7 MB
    (0.6 s at 20 Mbps × 2); the 252 tiles under a scrolled 1280×720 text
    window, 160–190 KB (40 ms). Text and UI compress much better than
    photos.
  - **Measured exactness:** on screen in the Mac app, the still part of the
    desktop matched a KWin screenshot of the host pixel for pixel (311 of
    720 tiles at one moment; the rest was a system monitor redrawing every
    100 ms, shown as video).
- **Frame tail** (`--idle-tail-ms`, default 150): after the last new frame,
  the host re-encodes it at the `--fps` cap for that long (tiny P-frames).
  The viewer's decode/present pipeline doesn't go cold, so the first frame
  after a pause isn't slow. First-frame-after-idle latency isn't measured
  yet. The tail starts only once the gap since the last new frame is 1.5×
  the usual one (motion has stopped), and re-encodes never delay a new
  frame: new frames have their own deadline. Before, a 60 Hz desktop under
  the 144 fps cap got re-encodes between its frames, and new frames queued
  behind them for 3.8 ± 2.3 ms (max 7.6), which shows as judder while
  scrolling on a 60 Hz viewer. After: 0.01 ± 0.01 ms with the test
  pattern drawn at 60 fps; the host's stats line reports it as "new
  frames wait".
- **Frame timing (experimental, off; Settings "Align frames to this
  display"):** the viewer reports its refresh (period, next refresh in the
  host's clock via clock sync) and capture → decoded p90 a few times a
  second (`DisplayTiming`), and asks for a virtual display at twice its
  refresh. The host then holds a new frame when the next one will still
  make the same refresh on the viewer, so each refresh gets the newest
  frame that makes it. The capture stream now offers KWin no frame-rate
  ceiling (`maxFramerate` 0/1). Without it KWin used the output's refresh
  at negotiation (60 Hz for a new virtual display), kept it after the mode
  became 120 Hz, and held every change until its next 60 Hz tick. After:
  the virtual display was captured at 143.7 fps and frame timing held
  356–437 frames per 5 s, sending 65–70 fps. It did not lower latency on
  the Mac, where presentation dominates (below).
- **Viewer present latency (measured):** the stats now report capture → on
  screen from Metal's `presentedTime` (display-synced presentation only;
  immediate mode reports none) and decoded → shown on the Mac's clock alone.
  On a 60 Hz MacBook display with "Smooth presentation": capture → on screen
  37 ms (network ~10 ms, decode ~1 ms) and decoded → shown 25 ms in one
  run, but 59–60 ms in another and 85 ms capture → on screen in a third:
  presentation adds 1.5–3.5 refreshes after decode and varies between
  runs. That's the largest latency left, larger than what frame timing can
  save. `CONTINUUM_TRACE_PRESENT=1` logs every 30th frame's timeline: a lone
  frame is on screen 3–4 ms after decode, but under a steady ~60 fps
  `nextDrawable()` blocks up to a refresh and about 49 ms (~3 refreshes)
  pass from commit to glass, in both immediate and display-synced mode.
  **Full screen is the fix:** same stream (vkcube, steady ~60 fps,
  `CONTINUUM_FULLSCREEN=1` to start in full screen, stats hidden),
  decoded → shown:

  | | immediate | smooth (display-synced) |
  |---|---|---|
  | window | 62–68 ms | 25–60 ms (earlier runs) |
  | full screen | **7.7–8.2 ms (p95 10)** | 52–56 ms |

  In full screen with immediate presentation macOS shows our frames
  without compositing them (about half a refresh: the wait for the next
  scanout), ~55 ms sooner than in a window. Display sync brings the deep
  queue back even in full screen, so full screen now always presents
  immediately ("Smooth presentation" applies to windowed mode only; no
  tearing was seen in full screen). Verified: entering full screen with
  smooth on switches to immediate, decoded → shown 7.5–12 ms.
  Windowed smooth with a `CAMetalDisplayLink` on the main run loop
  (`preferredFrameLatency = 1`, rendering the newest frame into the link's
  drawable): decoded → shown 58.9 and 59.4 ms in two runs vs 30.9 ms for
  the current path between them, so it's not used.
  Tried and reverted: one present in flight (waiting for the previous
  frame's presented callback throttled presents and made it worse), and
  presenting from a `CAMetalDisplayLink` with `preferredFrameLatency = 1`
  (its callback never ran from our render thread's run loop). Next to try:
  full screen with no overlays (direct to display), and the display link
  on the main run loop.
- **Mouse wheels** go to libei in whole notches. Sent as high-resolution
  fractions instead, some apps counted every small step as a full notch
  and scrolled far too fast. Trackpads send pixel deltas (smooth scroll),
  reshaped on the Mac first: macOS already speeds deltas up with finger
  speed and KDE apps add their own pixel→line gain, so fast swipes
  overshot. Settings → trackpad scroll acceleration (Flat |d|^0.55,
  Reduced |d|^0.75 by default, macOS as is; a 3-point step stays the
  same) and speed (0.25–2×, default 0.6×). Direction follows the Mac's
  setting ("Scroll in the same direction as this Mac").
- **Encoding stops at the viewer's refresh.** With KWin capture uncapped,
  frames can arrive faster than the viewer shows them (up to 81–85 fps
  measured for a 60 Hz Mac); rate control then budgeted bitrate/85 per
  frame and text got soft again. The encode cap and rate control's frame
  rate now stop at the viewer's refresh: the period frame timing reports,
  else the size message's refresh (which asks for twice the real one when
  frame timing is on). Measured after: rate control at 60 fps, target
  20 Mbps.
- **Pacer burst fits a whole frame:** the token bucket holds two frames of
  the encoder's VBV at the current bitrate plus 25% (FEC, headers), at least
  64 KiB, and starts full. A fixed 64 KiB had paced the rest of every big
  frame (scrolling text, refinement at 2× bitrate) at the pacing rate.
  Stats now report "send max" (encode done → last datagram); measured
  1.5–2.3 ms at 20 Mbps, with no adaptive-bitrate cuts. Datagrams now go
  out in `sendmmsg` batches of up to 64 (Linux) instead of a `sendto`
  each: send max 0.16–1.96 ms after, average send ~0.1 ms either way. The
  kernel's per-datagram work, not the syscall count, is most of it.
  Pacing and sending now run on their own thread (`video-send`): the video
  thread seals each part and queues it, so a big frame (keyframe,
  refinement, `--pace-mbps`) or a lossless tile burst draining no longer
  holds back the next encode. Two queues: video first, tiles only while no
  video waits (a tile batch yields between `sendmmsg` batches). Video
  frames stay in order and are never cut short or dropped: later frames
  reference them. Tiles may go out after a newer frame; the viewer drops
  any that frame changed. Bounded: two frames of video (counting the one
  being sent; a third waits, "send queue full" in the stats) and 128 KiB of
  tiles (the video thread compresses more only below that). "Send max" is
  now a frame's last part queued → its last datagram out, measured on the
  send thread (it no longer includes FEC and sealing; "encode" no longer
  includes sending). Measured on an M5 Mac over loopback, real desktop
  with lossless tiles, `--pace-mbps 10` to stretch sends: new frames
  waited up to 181 and 238 ms behind tile bursts before; at most 14.6 ms
  after (the connect keyframe; 0.1–5.4 ms otherwise). Send max went from
  0.05–1.1 ms to 2.9–4.1 ms: frames now wait for pacer tokens the tiles
  drained in the background, where before the tiles waited in front of the
  encode instead. Queue full 3× in the connect window (keyframe, max
  71 ms), 0× after. Default pacing and the test pattern at 60 fps:
  unchanged (60.2 fps, capture → delivered 5.7 vs 5.8 ms; send max
  0.06–0.10 ms).
- **Mouse moves aren't coalesced while streaming** (`NSEvent.
  isMouseCoalescingEnabled = false`): AppKit otherwise merges them to about
  the display refresh, ~8 ms average delay for pointer motion.
- **Adaptive bitrate ignores delay while a connection settles** (3 s after a
  viewer connects, 1.5 s after the encoder reopens). Frames captured while
  the encoder and virtual display are set up arrive 46–408 ms late; that
  read as congestion, cut the bitrate to 2 Mbps after every connect, and
  it took tens of seconds to climb back. Loss still counts.
- **Encoder frame rate follows the source.** Rate control budgets bitrate /
  fps per frame; told the 144 fps cap while a 60 Hz desktop sends 60
  frames, each frame got a 144th of the bitrate and most of it went
  unused (4.8 of 20 Mbps, text visibly softer while moving). The host
  measures the frame rate during motion and reconfigures NVENC to it
  (re-checked each second, changes over 15%): measured 16–23 Mbps used
  at 60 fps after. Re-encodes are paced at that rate too.
- **VRR** (default; `--keep-vrr` to leave it): while a physical monitor is
  streamed, its variable refresh is set to "never" through KScreen
  (`output.<name>.vrrpolicy.never`), then restored on switching away,
  disconnect or exit. Under VRR the output's refresh, and so the capture
  cadence, follows whatever is drawing. Outputs are matched by logical size
  plus nearest position: the portal reports positions as of session start,
  and the layout can move. libei absolute motion takes its origin from the
  EIS device regions for the same reason. Measured: DP-1 Automatic → never
  while streamed → Automatic after.
- **Clean exit:** SIGTERM/SIGINT are handled on one thread. It restores VRR
  and windows moved to the virtual display, then calls `_exit`, avoiding
  CUDA/PipeWire atexit handlers that hung `systemctl stop` for 10 s.
- **Panics:** a panic hook (installed first in `main`) logs the thread,
  message and location, then exits the same way with code 101. A dead
  `net` thread would otherwise leave a host that advertises but serves no
  one. The supervisor (systemd, the Mac app) restarts it. `exit` runs once:
  re-entered on the same thread (a hook panicked) it calls `_exit` at once,
  and hooks still running after 5 s are abandoned.
- **Encoder failures** (a VideoToolbox session invalidated by sleep or a GPU
  switch, a transient NVENC error) don't end the host. The encoder is
  dropped and the reopen path runs after 50 ms, doubling up to 2 s. That
  path sends the stream config (the viewer drops its lossless tiles) and
  forces a keyframe. A frame cut short by the failure spends its id, so the
  viewer counts it lost. The video loop gives up only after 5 failures in a
  row (opens and encodes alike) or 10 s without a successful encode.
- Encoding is capped at `--fps` even when the compositor delivers at display
  refresh. The newest frame of a burst is always encoded once its slot comes due.
- Encoder settings: no B-frames, `low_delay`/`ull` tuning, infinite GOP with
  keyframes on request, CBR with a 2-frame VBV (keyframes stay small).

Measured on an RTX 3060 at 4720×3840 (two monitors): encode 36 ms → 9.5 ms and
capture → received 65 ms → ~22 ms after switching to zero-copy, with GPU
import ~2.5 ms.

## Host on macOS

`crates/continuum-host/src/macos/`, on the objc2 framework crates
(ScreenCaptureKit, VideoToolbox, CoreMedia, CoreVideo, CoreGraphics, AppKit,
IOKit). `--source screen` is the default on macOS; the server loop is the
same as on Linux.

- **Capture** (`capture.rs`): one `SCStream` per display (the main display
  is display 0), at the display mode's pixel size, BGRA, sRGB, cursor
  excluded, `minimumFrameInterval` = 1/`--fps`, queue depth 6 (the slot's
  newest frame, one being encoded and the last one kept for re-encodes
  stay well inside it). Each complete frame's IOSurface-backed
  `CVPixelBuffer` goes into the `FrameSlot` as `Frame.native`, with no copy.
  Idle frames (SCK's "nothing changed") aren't published, so a still screen
  costs nothing. Inactive displays publish a standby frame every 500 ms,
  as on Linux, so display switching (`FrameSlot::select`) shows current
  content at once.
  - **Damage** comes from `SCStreamFrameInfoDirtyRects`. They're in frame
    pixels: captured at half the display's size, the rects spanned the
    1280 px frame, not the 2560 pt display. A complete frame with no rects
    (the first one) counts as all changed.
  - **Capture time** is the frame's `SCStreamFrameInfoDisplayTime` (when it
    was composited), not when the callback ran, so "capture → received"
    includes SCK's own delay.
  - **Displays that sleep** aren't listed by SCK, and a running stream
    stops ("Failed to find any displays"). The host wakes them
    (`IOPMAssertionDeclareUserActivity`) at startup, holds a
    `PreventUserIdleDisplaySleep` assertion while a viewer watches (through
    `StreamHooks`), and restarts stopped streams while one does.
  - **Paused while nobody watches.** SCK costs the WindowServer even when
    no frame is used: with the lock screen's animated wallpaper on screen,
    WindowServer took 26% CPU next to an idle host that kept capturing, 21%
    with no host. Five seconds after the last viewer leaves (so a quick
    reconnect skips the restart), the capture watchdog (`power.rs`) stops
    every stream (`Capture::pause`). `FrameSlot::discard` then drops each
    display's frame and marks everything captured until then stale, so the
    server waits for a current picture instead of sending the old one. When
    a viewer connects, the `StreamHooks` call wakes the display and starts
    all streams at once (`Capture::resume`): running again after 69–113 ms.
    The first frame reached the probe 84–100 ms after it started connecting,
    against 33–38 ms while capture runs (a host's first connection also
    creates the encoder: 148–191 ms against 113–117 ms). That's cheap enough
    that raising `minimumFrameInterval` while idle wasn't needed. Each
    stream's first frame is complete and counts as all changed, so lossless
    tiles are re-sent in full. A stream that fails to start (display
    asleep) is left to the watchdog's restart. The idle host process
    measured 0.4–2% CPU (network and cursor timers), against 1.4–2% before,
    and 5.5–6.5% once a viewer had come and gone: the video loop polled
    every 200 µs for a frame nobody was waiting for. With no viewer it now
    sleeps until a frame comes or a viewer connects (`FrameSlot::set_watched`
    wakes it).
- **Encode** (`vt.rs`): VideoToolbox driven directly, hardware encoder
  required. HEVC Main (H.264 High with `--codec h264`), real time, no frame
  reordering, `MaxFrameDelayCount` 0, infinite GOP with keyframes on
  request, BT.709, `MinAllowedFrameQP` from `--min-qp`, constant-quality
  rate control (below). `set_bitrate` (adaptive bitrate) and
  `set_frame_rate` (the measured source rate) apply live. The output callback's length-prefixed
  NAL units become Annex B, with VPS/SPS/PPS in band before keyframes.
  There's no intra refresh or reference invalidation in VideoToolbox, so
  `--codec auto` picks HEVC with keyframe recovery. The FFmpeg encoders
  remain the fallback (`--encoder NAME`, or if VideoToolbox fails); they read
  the capture buffer's memory directly.
  - **Measured** at 2560×1664 on an M5 (macOS 27), live desktop, probe on
    the same Mac:

    | Setup | Encode / frame | Capture → received |
    |---|---|---|
    | Low-latency rate control, capture surface encoded directly | 12.6 ms | ~13 ms |
    | Standard rate control, capture surface directly | 9–12 ms | 11–15 ms |
    | **Default:** BGRA → 4:2:0 with `VTPixelTransferSession`, then encode | 9.2 ms (≈4.4 + 4.5) | 9.3 ms |
    | **`--capture-yuv`:** SCK delivers 4:2:0, encoded directly | 7.3 ms | 7.6 ms |

  - **Rate control: constant quality, steered.** VideoToolbox's bitrate
    modes leave desktop video soft. The first version (`AverageBitRate`
    plus `DataRateLimits`) used 1.3–3.9 Mbps of a 40 Mbps budget live,
    visibly worse than Linux. Measured offline (`rc_bench` in `vt.rs`) at
    2560×1664, 20 Mbps, 60 fps, on a desktop screenshot held still for
    0.5 s, scrolled 8 px per frame for 1 s, then still. Luma PSNR is
    against a near-lossless encode of the same frames, since ffmpeg's own
    RGB → YUV differs from VideoToolbox's and capped a PSNR against the
    source at ~45 dB:

    | Mode | Bitrate | PSNR still / scrolling / settled |
    |---|---|---|
    | `AverageBitRate` + `DataRateLimits` | 2.3 Mbps | 46.8 / 46.3 / 46.1 dB |
    | `AverageBitRate` | 6.1 Mbps | 48.9 / 51.0 / 54.5 dB |
    | `ConstantBitRate` | 35 Mbps | 46.8 / 46.5 / 46.3 dB |
    | `Quality` 0.95 | 4.3 Mbps | 56.6 / 56.5 / 56.4 dB |
    | **Quality, steered (default)** | 5.4 Mbps | 55.4 / 55.6 / 55.7 dB |

    `DataRateLimits` held output near an eighth of the target (a byte limit
    read as bits?), and `ConstantBitRate` pads without sharpening. `Quality`
    ignores `AverageBitRate` (25 Mbps on detailed content with an 8 Mbps
    target), so `QualityControl` steers it. It starts at 0.95 and drops
    0.05–0.15 at a time while the output (measured since the last change,
    over at least 250 ms) is above the target, or at once for a frame worth
    a quarter second of budget. It climbs 0.02 per 250 ms while under 60%
    of the target, within 0.3–0.95. Keyframes are encoded at no more than
    0.75: at 0.95 a detailed frame was ~2.5 MB, and later frames refine
    still areas anyway. On detailed content (a fractal with grain,
    scrolled) the scrolling phase used 19.5 Mbps of 20, and 8.0 of 8. Live,
    the same desktop sends 2–19 Mbps by what changes, with about the same
    encode time (9.6–11.3 ms here, under load).
  - **Low-latency rate control** (`kVTVideoEncoderSpecification_
    EnableLowLatencyRateControl`) holds every frame to its share of the
    bitrate, but cost a fixed ~10 ms per frame for HEVC here, on synthetic
    and live frames alike, against ~4.5–6 ms without it. It also drops
    frames that don't fit (with noise frames at 20 Mbps, most of them). It's
    opt-in: `--vt-low-latency`. `RealTime`, `MaximizePowerEfficiency`,
    `ReferenceBufferCount` 1 and spatial AQ off changed nothing measurable.
  - **Capture surfaces are slow to read.** The same frame copied into a
    VideoToolbox-allocated buffer encoded in 6.0 ms against 9–12 ms straight
    from the SCK surface. Whatever reads a fresh SCK surface first pays
    ~4 ms (the copy, the GPU transfer or the encoder), which looks like
    waiting for the compositor's GPU work on it. Stripping its color
    attachments helped a little (8.8 ms); the GPU transfer into the
    encoder's own 4:2:0 pool, which also spares the encoder its RGB → YUV
    pass, is what the default uses.
  - **`--capture-yuv`** has SCK convert in its own composition pass (BT.709
    matrix). It's 1.9 ms faster per frame, but lossless tiles need exact
    BGRA, so the host turns them off for such frames (`tiles::read_pixels`
    refuses 4:2:0). The Mac viewer asks for tiles by default, so BGRA is the
    default.
  - **No colour matching.** SCK tags its frames sRGB, and VideoToolbox
    colour-matched them into Apple's BT.709 (gamma ~1.96) on the way to the
    encoder. The viewer shows decoded video as sRGB, so the video came out
    with darks 4 levels brighter and mid-tones 10–14 darker than the
    lossless tiles drawn over it: rectangles of a different colour.
    Measured with the probe, comparing tiles with the decoded frame they
    cover. The host now removes the buffer's colour tags before encoding
    and sets only the BT.709 matrix. Video minus tiles is now within ±1
    level on average (a few levels on saturated blues, from 4:2:0 chroma),
    in both capture formats.
  - **Static refinement.** A still screen stayed at the quality it had when
    motion stopped (down to 0.3 after a burst). Nothing is encoded while
    nothing changes, so the control loop never raised it, and only lossless
    tiles sharpened it (sent once, not resent if lost). VideoToolbox takes
    no per-region QP, so the server's refinement passes (`--refine-ms`,
    hint with a negative QP offset) re-encode the whole frame at quality
    0.95. Unchanged areas cost little. Measured on a 2560×1664 screenshot
    left at 0.3: RGB PSNR 33.6 → 42.8 dB from one 353 KiB frame (4:2:0
    caps it near 45 dB). Refinement bytes don't feed the control loop. The
    catch: while something else keeps moving, each pass encodes that at
    0.95 too, so passes share a budget of half the target bitrate (saving
    up at most a second of the full target). Live at 8 Mbps with a busy
    screen, refinement averaged ~4 Mbps; on a still screen it's one pass
    per settle.
- **Input** (`input.rs`): `CGEventPost` at the HID tap from a
  `HIDSystemState` source. Keys map USB HID usages to `kVK_*` codes;
  modifiers are posted as `FlagsChanged` and their flags (generic plus
  left/right device bits) go on every event, so shortcuts work. Mouse
  buttons carry click counts (same button within 500 ms and 4 pt), so
  double-clicks select words. Absolute motion maps to the active display's
  bounds in points; relative motion adds deltas (and sets the event's delta
  fields, for games). While a button is held, motion is sent as drags.
  Smooth scrolling goes in pixel units, wheels in whole lines; the viewer's
  deltas already have macOS's sign. Posting needs the Accessibility
  permission: the host checks with `CGPreflightPostEventAccess` at startup,
  asks macOS to prompt, and logs clearly that input is ignored otherwise.
- **Cursor** (`cursor.rs`): frames are captured without the cursor. A thread
  reads the position every 4 ms (`CGEventGetLocation`, normalized to the
  active display) and renders `NSCursor.currentSystemCursor` every 33 ms at
  the display's pixel scale into premultiplied BGRA for the `CursorFeed`;
  identical shapes are deduplicated there.
- **Audio** (`audio.rs`): the first display's stream also captures system
  audio (48 kHz stereo float, planar; this process excluded), which goes
  through the same Opus encoder and packets as on Linux. Samples are
  dropped while no viewer listens.
- **Clipboard** (`clipboard.rs`): `NSPasteboard.changeCount` polled every
  250 ms, as the viewer does: text, or images as PNG (TIFF converted).
  Viewer images are written as PNG plus TIFF. Items marked concealed,
  transient or auto-generated aren't sent; fingerprints stop echoes.

- **In the Mac app** (`apps/macos/Sources/ContinuumViewer/HostService.swift`,
  `HostMenu.swift`, `HostSettings.swift`): viewing and hosting are one app,
  as in Parsec. `build.sh` bundles the host as
  `Contents/MacOS/continuum-host`; with Settings → Hosting on, `HostService`
  runs it as a child process (SIGTERM to stop), so it shares the app's
  Screen Recording and Accessibility grants. Settings map to host flags;
  changing one restarts the host, but only once no viewer is connected. A
  host that exits is restarted after 1 s, doubling to 30 s. Status comes
  from the host's log lines (fingerprint, `listening on`, viewer
  connected/disconnected, paired, rejected, `Error:`). Pairing is the
  host's `--pair`: "Accept new viewers" turns itself off once the viewer
  that paired disconnects. Paired viewers are read from (and forgotten in)
  the host's trust file, `~/Library/Application Support/continuum/viewers`.
  While hosting, a status item shows the state and viewers, and the app
  drops its Dock icon when no window is open (closing the last window no
  longer quits). "Open at login" is `SMAppService.mainApp`; opened as a login
  item with hosting on, the app starts in the menu bar only.

Verified end to end on one Mac with the probe: the decoded stream against a
`screencapture` of the same moment (same geometry and colours, cursor
absent), absolute motion (lands on the exact point), typing with Shift and
⌘ shortcuts (⌘A, text, ⌘S into TextEdit), double-click word selection,
smooth scroll direction, cursor shapes (arrow, I-beam), system audio (peaks
while a sound plays), and the clipboard both ways.

Not done: several displays at once was not tested (one built-in display
here); display hot-plug and mode changes need a host restart; no virtual
display (a CGVirtualDisplay equivalent of KWin's); refinement is whole
frame, not per region (VideoToolbox takes no QP maps); input at the login
window is refused by macOS (secure input).

## Direct NVENC and progressive frames

**Preset and AQ** (`--nvenc-preset 1..7`, `--aq off|spatial|temporal`;
defaults P1, off). Measured on the RTX 3060, HEVC, ultra-low-latency
tuning:

- **Encode time at 2560×1440 (live):**

  | Setting | Encode time |
  |---|---|
  | P1 | ~2.5 ms |
  | P1 + spatial AQ | 3.1 ms |
  | P3 | 3.5 ms |
  | P4 | 5.4 ms |
  | P4 + AQ | 6.4 ms |

- **Quality** (offline with FFmpeg's hevc_nvenc, same engine, CBR 6 Mbps,
  no B-frames, PSNR / SSIM against the source):

  | Source | P1 | P3 | P4 | Spatial AQ |
  |---|---|---|---|---|
  | `testsrc2` | 30.74 / 0.9724 | 30.72 / 0.9726 | 30.73 / 0.9731 | +0.003 SSIM |
  | Scrolling text | 29.26 / 0.9908 | same | same | same |

So the slower presets buy nothing measurable with this tuning, and AQ is a
small gain on motion only. Both stay opt-in.

On Linux with zero-copy GPU frames, the host drives NVENC directly
(`linux/nvenc.rs`; bindings generated at build time from the vendored
`nvenc/nvEncodeAPI.h`, `libnvidia-encode` loaded at runtime) instead of going
through FFmpeg. It registers the pooled CUDA frames once and maps them per
frame, and keeps the same H.264 intra-refresh, CBR and BT.709 settings. FFmpeg
remains the fallback (`--no-direct-nvenc`).

Frames can travel as **parts**: each `VideoShard` carries a part index, and
`frame_flags::LAST_PART` marks the last one. Each part is its own FEC block,
and the viewer assembles parts in order. This is meant for sub-frame readback:
with `--slices N`, NVENC splits the frame and the host sends each slice as soon
as `nvEncLockBitstream(doNotWait)` reports it finished.

**Measured (RTX 3060, driver 615, 1440p):** sub-frame readback does not stream
on this GPU. The first non-blocking lock returns only after ~2.6 ms (≈ the whole
encode), with 3 of 4 slices already done. With intra refresh enabled it reports
no partial slices at all. So slicing saves nothing here and `--slices` defaults
to 1. Direct NVENC still matches FFmpeg's latency and doesn't pad CBR: on the
same desktop it ran at ~9 Mbps against FFmpeg's ~24 Mbps, which matters on
Wi-Fi.

## Virtual display (KDE)

`linux/kwin.rs`. The viewer reports its video area in pixels plus backing
scale (`ViewerSize`, on connect and debounced on resize). The host asks KWin
for a virtual output through the privileged `zkde_screencast_unstable_v1`
protocol (`stream_virtual_output`) and captures its PipeWire node like the
portal monitors: zero-copy, cursor metadata, intra refresh.

- **Size follows the stream.** KWin resizes a virtual output to whatever size
  its screencast stream negotiates. Our stream offers exactly the viewer's
  size, and a window resize renegotiates it, so the output is resized in
  place and its windows stay put.
- **Refresh and scale.** KWin gives such outputs a 60 Hz mode, lets its
  output config pick the scale, and re-applies its saved mode whenever outputs
  change. The host sets a custom mode at the stream rate plus the viewer's
  scale through `kscreen-doctor` (which also updates the saved config),
  re-applies until the output matches, and removes stale custom modes.
- **Lifecycle.** The display is listed from startup as a size-0 placeholder,
  so the viewer keeps its own window size instead of fitting a monitor first.
  It's created on the first `ViewerSize` and becomes the active display. It's
  removed 10 s after the viewer leaves, so a reconnect doesn't move windows.
- **Input.** The pointer is placed with `org_kde_kwin_fake_input`
  (`pointer_motion_absolute` in compositor coordinates, from the output's
  `xdg_output` geometry). KWin's libei absolute device only has regions for
  the outputs that existed when the session started. Keys, buttons and
  scrolling go through libei (or the portal).
- **Permission.** KWin only exposes these protocols to executables named by a
  `.desktop` file with `X-KDE-Wayland-Interfaces`.
  `continuum-host --install-desktop-file` writes one for the running binary.
- **Windows** (default; `--no-move-windows`): once the output has its final
  mode, the host loads a KWin script over D-Bus (`org.kde.KWin /Scripting`,
  via `busctl`). It records each normal window's output and sends the window
  to the virtual display. It also registers a hidden global shortcut that
  moves those windows back. When the display is removed (10 s after the
  viewer leaves), the host invokes that shortcut through kglobalaccel and
  unloads the script. Measured: windows went to the virtual display on
  connect and came back to DP-1 / DP-2 after disconnecting. A host killed
  mid-stream leaves the script loaded; the next start unloads it, and KWin
  itself moves windows off a vanished output.

Not done: powering the physical monitors off while streaming (KWin wakes
outputs on any input, including ours, so DPMS doesn't stick; disabling the
outputs is possible but risky if the host dies), and GNOME (Mutter
`RecordVirtual`) or wlroots (headless output) equivalents.

## Audio

- **Host** (`linux/audio.rs`): a PipeWire capture stream with
  `stream.capture.sink=true` (the default output's monitor), 48 kHz stereo
  float, `node.latency` 10 ms. It's encoded with libopus in restricted
  low-delay mode, 10 ms frames, 128 kbps (`--audio-kbps`, `--no-audio`). The
  stream is paused unless a viewer is connected with audio enabled.
- **Transport**: each packet carries the frame and the previous one, so any
  single loss is recovered from the next packet; it never waits on video.
- **Viewer** (`continuum-core/src/audio.rs`, `AudioReceiver`): reorders and
  drops late packets, restores lost ones from the copy, and conceals up to
  30 ms with Opus PLC. The jitter buffer starts at 20 ms, deepens 5 ms per
  underrun (not for blackouts with no packets for 80 ms+, which no buffer
  covers), shrinks 2 ms after 8 s calm, and drops audio rather than let
  latency exceed target + 30 ms. An `AVAudioSourceNode` pulls from it on the
  render thread (`cn_audio_read`). There's no explicit lip-sync: audio and
  video each run at minimum latency.
- libopus links dynamically on Linux and statically on macOS (from
  Homebrew), so the viewer's staticlib carries it.

## Clipboard

Text (up to 512 KiB) and images as PNG (up to 16 MiB), both directions,
sent as reliable 1200-byte chunks of one serial
(`continuum-core/src/clipboard.rs`). Senders keep at most 256 chunks unacked
(a 2 MB screenshot takes a fraction of a second on the LAN), and a newer copy
cancels one still in flight. Only changes made during the session sync;
nothing is pushed on connect.

- **Host** (`linux/clipboard.rs`): `ext_data_control_v1` (KWin ≥ 6.3,
  wlroots). The selection is read when it changes, as text if offered,
  otherwise `image/png`. The host takes the selection to serve what the
  viewer sends. This needs no portal session or
  approval dialog, which matters when the host's screen is off. The portal
  Clipboard interface would be the GNOME route.
- **Viewer** (`ClipboardSync.swift`): polls `NSPasteboard.changeCount` every
  250 ms. Images go as PNG (TIFF is converted), unless the copy is a file.
  Host images are written as PNG plus TIFF, since many Mac apps only paste
  TIFF. Items marked concealed, transient or auto-generated
  (nspasteboard.org, used by password managers) are never sent.
- **No echo**: both sides remember the fingerprint (host) or `changeCount`
  (viewer) of what they just applied.
- Toggle: ⌃⌥⌘C / Stream menu / HUD, remembered by the viewer;
  `--no-clipboard` on the host.

## Cursor

The portal is asked for `CursorMode::METADATA` (falls back to embedded;
`CONTINUUM_CURSOR=embedded` forces it), so the cursor is not in the video.
Each PipeWire buffer may carry `SPA_META_Cursor`. The host converts the bitmap
to premultiplied BGRA and sends it as reliable `CursorShape` chunks only when
it changes. It also sends `CursorState` (visible + position) on change and
every 500 ms. The viewer installs that image as its own `NSCursor`, scaled to
the drawn size of the remote screen, so the pointer moves with zero network
latency and only clicks round-trip. When the host hides the cursor or it's on
another display, the viewer hides it too. Cursor-only PipeWire updates no
longer produce encoded frames.

## Viewer presentation

- **Decode:** VideoToolbox outputs NV12 in the stream's own range (420v/420f),
  with no conversion pass. The Metal fragment shader converts YUV→RGB using
  the frame's matrix attachment (BT.709/601/2020).
- **Colour:** the layer is tagged sRGB. Desktop pixels are sRGB-encoded, and
  the shader's matrix only undoes the encoder's RGB→YUV. Measured with an
  sRGB grey ramp (16…240) on the host, captured from the viewer window and
  converted to sRGB:
  - Tagged BT.709 (before): 4 37 70 104 138 172 205 239, up to 12 levels
    dark in the shadows.
  - Tagged sRGB: 16 48 80 112 144 176 208 240, exact.
- **Scaling:** frames up to 16 px (or 2%) smaller than the drawable are drawn
  1:1, centred on whole pixels, instead of being stretched. The virtual
  display rounds its width down to a multiple of 8 for KScreen, and
  stretching those few pixels resampled every edge. At 1:1 the bilinear
  sampler hits texel centres, so it's an exact copy.
- **Presentation:** presents happen on a dedicated render thread with
  latest-wins handoff, `displaySyncEnabled = false`, and frames skipped while
  the window is occluded. Settings → "Smooth presentation" (`presentSmooth`)
  switches live to `displaySyncEnabled = true` with 2 drawables. Frames then
  land on refresh boundaries, for steadier motion at up to one refresh of
  latency.
- **System shortcuts** (Settings, opt-in): a session-level `CGEvent` tap
  (`SystemKeyTap`) runs while streaming in the focused window. It takes every
  key event, so ⌘Tab, ⌘Space and ⌃←/→ reach the host instead of macOS, and
  hands it to the stream view; the ⌃⌥⌘ hotkeys still act locally. It needs
  Accessibility permission. macOS asks once per launch, and an ad-hoc-signed
  rebuild may need the grant again.
- **Prefer the local network** (Settings, default on): `LANPreference`.
  - A name that resolves to both a Tailscale address (100.64.0.0/10,
    fd7a:115c:a1e0::/48) and a LAN one is dialled on the LAN.
  - A name that resolves only to Tailscale is matched to the Bonjour host
    with the same pinned key fingerprint (`known_hosts`), and that host's LAN
    address is used. Measured: `archtea:9870` → 10.0.0.60.
  - The host doesn't advertise mDNS on VPN interfaces (tailscale*, wg*,
    tun*, zt*).
  - On macOS the host registers through the system's mDNSResponder
    (`DNSServiceRegister`) instead of its own responder (`mdns-sd`, still
    used on Linux). Its own responder left its records behind when the host
    exited (`_exit` skips the goodbye), so each restart found its name
    taken and became "name-2", "name-3", ...; it also claimed the Mac's
    `<hostname>.local`, and macOS renamed the Mac to resolve the conflict.
    mDNSResponder withdraws the service when the process exits, however it
    exits. On Linux the service is now withdrawn on SIGTERM/SIGINT.
- **Full screen** (⌃⌥⌘F, HUD, Stream menu): edge to edge by default.
  - Borderless (`StreamWindow` overrides `canBecomeKey`), framed to the
    whole `screen.frame` including the notch strip, at `.mainMenu + 1` with
    the menu bar and Dock hidden.
  - It drops to normal level while another app is active.
  - The notch covers ~310 pt in the middle of the remote's top strip.
  - Settings → "Use macOS full screen" picks native full screen instead (own
    Space, swipeable, but below the notch with a black band).
- **Refresh rate:** a `CADisplayLink` pins the panel to its maximum refresh
  while streaming, so ProMotion doesn't drop to a low rate between frames.
- **Overlays:** overlay hosting views are hidden whenever they have nothing to
  show, so the Metal layer is composited alone.

## macOS viewer on Wi-Fi

AWDL (AirDrop/Continuity) periodically takes the Wi-Fi radio off-channel. When
it's active, the link drops everything for 50–100 ms every ~500 ms. That's
visible with plain `ping` and unfixable by FEC. Use Ethernet, or bring
`awdl0` down while streaming (`sudo ifconfig awdl0 down`; it comes back on
its own when AirDrop is used).

## Input on Wayland

- **libei (default):** right after the RemoteDesktop session starts, the
  host calls `ConnectToEIS` and speaks EI over that socket with `reis`
  (`linux/eis.rs`). Events go straight to the compositor, with no D-Bus
  round trip each.
  - A thread does the handshake, binds the seat's pointer, absolute
    pointer, keyboard, button and scroll capabilities, and tracks devices
    as they're resumed and paused.
  - Every event type goes through EIS: keys and buttons (evdev codes),
    relative motion, absolute motion, smooth scroll (pixels) and wheel
    notches (`scroll_discrete`, 120 per notch). Each event starts emulating
    on its device if needed and ends with its own frame, timestamped with
    CLOCK_MONOTONIC.
  - Absolute motion goes to physical displays in global logical coordinates
    (the EIS region origin for that output, else the stream position, plus
    size).
  - The virtual display's pointer stays on KWin fake input.
  - An event falls back to the D-Bus call below only if EIS can't take it:
    the connection closed, no resumed device has the capability, or an
    absolute point lies outside every region. Once `ConnectToEIS` succeeds
    the portal routes input only through EIS, so those fallbacks can fail
    (logged as "input injection failed").
  - On KWin 6.8, KWin provides an absolute device with one region per
    monitor, plus a relative pointer and a keyboard. Pointer motion was
    verified end to end.
- **Portal D-Bus calls** (`--no-libei`, or when `ConnectToEIS` isn't
  offered): NotifyKeyboardKeycode / NotifyPointer*, one D-Bus call per
  event.
- **Never both.** Once `ConnectToEIS` has succeeded, xdg-desktop-portal
  refuses every Notify* call for that session ("Session is not allowed to
  call NotifyPointer methods": its notify check fails for sessions that use
  EIS; the message is in xdg-desktop-portal 1.22 on the development PC).
  Events EIS can't take (no resumed device with the capability, the EI
  connection closed) used to fall back to those calls and fail. They're now
  dropped, with a debug line at most every 5 s. A closed EI connection
  therefore stops input until the host restarts; reconnecting needs a new
  portal session. The journal on the development PC had no "input
  injection failed" lines (it only reached back two days), and the one EI
  close it recorded was followed by no input.

## Linux app

`apps/linux` builds `continuum`, a native Wayland app that views remote hosts
and hosts this PC, like the Mac app. Target desktop: KDE Plasma on Wayland.

### Stack

| Part | Choice | Why |
|---|---|---|
| Language | Rust, with `continuum-viewer-ffi` as a crate (its `rlib`) | The viewer core's Rust API directly (`Client`, `Handler`): no C ABI hop |
| Discovery | `mdns-sd` | The host's own responder; `_continuum._udp` with the `fp` TXT key |
| Audio | `cpal` (ALSA, so PipeWire's ALSA plugin on Plasma) | The output callback pulls from the core's jitter buffer, 240 frames (5 ms) at a time |
| Clipboard | `arboard` with `wayland-data-control` | Works without focus; polled, fingerprints stop echoes |
| Decode | FFmpeg: Vulkan Video on the presenting device (zero-copy), then NVDEC (copied into Vulkan images on the GPU) or VAAPI (DMA-BUFs mapped into Vulkan), software last; one that can't decode the stream hands it on | `CONTINUUM_HWDEC=cuda\|vaapi\|vulkan\|none` overrides |
| Presentation | Vulkan (`ash`) on the window's `wl_surface`, MAILBOX, else IMMEDIATE, else FIFO, on a device shared with FFmpeg | FIFO when Smooth presentation is on |
| Stream window | `smithay-client-toolkit` on its own Wayland connection and thread | relative-pointer, pointer-constraints, keyboard-shortcuts-inhibit, cursor-shape, fractional-scale + viewporter |
| Home, Settings, log | GPUI (Zed's UI framework) with gpui-kit's components | See below |
| Tray | `ksni` (StatusNotifierItem) | Plasma's tray speaks SNI natively |

**GPUI.** The windows are GPUI views (`ui/`), with gpui-kit's components
(buttons, inputs, and its settings view: sidebar, search, grouped rows
bound to get/set closures). GPUI draws with wgpu on Vulkan, keeps running
with no window open (hosting in the tray) and opens windows again on
demand, which an eframe app can't (no hiding on Wayland, no second event
loop). It replaced Slint, which needed an attribution badge under its
royalty-free licence; GPUI and gpui-kit are Apache-2.0. gpui-kit pins its
GPUI snapshot (published as `gpui-pre`).

App logic is a GPUI global (`ui::Core`: streams, hosting, the tray, the
windows); what the windows show is an entity (`ui::Model`) they observe.
Other threads post messages (`ui::post`) to a foreground task.

**The desktop's look (`look.rs`).** The app looks like a KDE application
rather than its own design:
- Colours, fonts and icon theme: `kdeglobals` gives the colour scheme's
  Window, View, Button, Selection, Tooltip and Header sets (or the scheme
  it names, from `color-schemes/`), the accent colour (which recolours the
  selection and the focus and hover decorations, as Plasma does), the UI
  and fixed-width fonts (points at 96 dpi) and the icon theme. Without a
  scheme, Breeze Light, or Breeze Dark when the portal's
  `org.freedesktop.appearance color-scheme` prefers dark.
- Reloading: `kdeglobals`' modification time is checked every 2 s, so a
  theme change in System Settings reaches open windows. Verified in the
  nested KWin: the scheme switched from the development PC's to Breeze
  Light and then Breeze Dark, each live.
- `ui::theme` maps the palette onto gpui-kit's theme. Pages and the
  sidebar use the Window colours, lists and setting groups View, checked
  switches and selected rows the Selection colours. Frames are the text
  colour at a fifth over the background, as Breeze draws them.
- Icons: looked up the freedesktop way, through the icon theme, the
  themes it inherits, Breeze (Dark) and hicolor, closest size first.
  Toolbar and sidebar icons need one-colour SVGs (KDE's
  `ColorScheme-Text` class or `currentColor`) because GPUI tints them like
  text, so a theme's colour version is passed over for the next theme's.
  kora, for one, draws several action icons in colour. Plain names come
  before `-symbolic` ones, as KDE applications ask: kora's
  `application-menu-symbolic` is a gear, its `application-menu` the
  hamburger. List and placeholder icons are drawn in colour when the
  theme's is. For those the nearest size at or above the one asked for
  wins, because Breeze draws `computer` in one colour up to 24 px and in
  colour at 64. Anything missing falls back to gpui-kit's bundled Lucide
  icons.
- The windows: the home window is a toolbar (Connect…, Refresh,
  Configure, the menu), the address bar under it, KDE-style inline
  messages, the hosts as a list with section headers and a status bar.
  Settings is gpui-kit's settings view with an icon for each page.
- The stream overlays (`stream/overlay.rs`) are drawn on the CPU, so they
  take the same palette, fonts and icons (resvg, already in the tree for
  GPUI):
  - the controls bar: a panel with the host and "display · size", and an
    icon button per action, with checked ones in the selection colour, a
    tooltip under the hovered one and Disconnect in the negative colour;
  - the stats in the fixed-width font, moved below the bar when they'd
    overlap;
  - the connecting and reconnecting notices, with an icon.

### Threads

- **UI (main):** GPUI. Discovery and host status change on other threads;
  a 300 ms timer polls them, so a chatty host log can't flood the UI.
- **Network (`continuum-net`, from the core):** reassembly, then decode right
  there, as the Mac app does. The decoded picture goes to the render
  thread's latest-wins slot (`render::Pending`). A picture replaced before
  it was drawn counts as "replaced" in the stats.
- **Render (`stream-render`):** owns all Vulkan state. It waits for a
  picture, tile changes or a resize, uploads the planes, draws, presents.
  One frame in flight: the GPU work is well under a millisecond, and waiting
  for it keeps one upload buffer.
- **Window (`stream-window`):** its own Wayland connection, a calloop loop.
  Input goes from here straight to `Client::send_input`. Commands from the
  network thread (cursor shapes, keyframe requests, decode times) come in
  over a calloop channel.
- **Audio, clipboard:** a thread each.

### Decode

- Annex-B in (`AccessUnit::to_annexb`), with `AV_CODEC_FLAG_LOW_DELAY`, one
  thread for hardware and slice threads only for software, so every packet
  gives its picture back at once.
- **Zero-copy (`stream/gpu.rs`):** FFmpeg creates the Vulkan device
  (`av_hwdevice_ctx_create` on the discrete GPU, with
  `VK_KHR_surface`/`VK_KHR_wayland_surface` and `VK_KHR_swapchain` added
  through its `instance_extensions`/`device_extensions` options), and the
  renderer adopts its instance, device and a graphics queue that can present
  to the window. The decoder gets the same device, so Vulkan Video decodes
  into images the renderer samples where they are:
  - Plane views (R8 + R8G8 for NV12) on FFmpeg's multi-planar images, which
    it creates mutable-format; one image per plane works too. If neither,
    the frame is downloaded instead.
  - Each submission that samples a frame waits on its timeline semaphore at
    `sem_value` and signals `sem_value + 1`, transitions it from the layout
    FFmpeg recorded, and writes the new layout and value back, all under
    FFmpeg's frame lock, from reading those fields to submission.
  - Queue access goes through FFmpeg's `lock_queue` (its queues are created
    internally synchronized, so the queue comes from `vkGetDeviceQueue2`
    with those flags), and the renderer never calls `vkDeviceWaitIdle`
    (FFmpeg submits from the decoding thread): `vkQueueWaitIdle` on its own
    queue instead.
  - The decoder waits up to 1.5 s for the renderer to say whether it shares
    a device; the renderer starts with the window, before the first frame.
- **NVDEC and VAAPI keep their pictures on the GPU** too, when they run on
  the renderer's (`decode::Interop`). NVDEC's CUDA device is derived from
  FFmpeg's Vulkan device, and CUDA copies each picture into a pool of
  Vulkan images, one per plane (`av_hwframe_transfer_data` from CUDA to
  Vulkan, synchronised through the images' exported timeline semaphores).
  Only from an NVIDIA device: deriving from any other, FFmpeg 9 reports
  success when no CUDA device matches, and the context is unusable
  (`cuCtxPushCurrent`: invalid argument). VAAPI opens on the render node of
  FFmpeg's GPU (`VK_EXT_physical_device_drm`), and each surface is mapped
  through frames derived from VAAPI's (`av_hwframe_map`: its DMA-BUFs
  imported as images of their own, its implicit fence as a semaphore), so
  views of those are cached per frame, not per pool. Not on NVIDIA, where
  VAAPI is nvidia-vaapi-driver: its surfaces took longer to map than to
  copy (measured below). If handing a picture over fails, that decoder
  copies from then on.
- Otherwise (`CONTINUUM_HWDEC=none`, a decoder on another GPU than the
  renderer, or `CONTINUUM_DEBUG_DOWNLOAD=1`) the picture is copied to
  system memory (`av_hwframe_transfer_data`) and uploaded through a staging
  buffer, with `bufferRowLength` taken from FFmpeg's line size, so there's
  no repacking. NV12, I420 and I444 (HEVC 4:4:4) are drawn; the matrix
  (BT.709/601) and range come from the frame.
- **A decoder that can't decode the stream hands it on** to the next
  candidate, with the same packet (the keyframe that starts the stream).
  FFmpeg offers a hardware format and takes it back when setting it up
  fails; `get_format` then returns none rather than decoding in software.
  Before, a Vulkan device without video decode, or without the codec,
  meant software decoding, and for AV1 no pictures at all: FFmpeg's own
  AV1 decoder (the one that can use hardware) has no software path.
  Verified with `RADV_DEBUG=novideo` on the 610M: H.264 and AV1 went
  Vulkan → NVDEC → VAAPI, with no decode errors and exact pictures.
- **Only the picture's part of FFmpeg's images is drawn.** A pool's images
  have the coded size (H.264 at 1080p: 1920×1088, Vulkan Video and NVDEC
  alike). Sampling all of it squeezed the picture by 8 rows, showed the
  padding along the bottom, and put the lossless tiles (drawn at the
  stream's size) out of line with the video. The shader scales its
  coordinates to the picture (`crop`, from the pool's size; mapped VAAPI
  images are the picture's size) and keeps each plane's within its last
  real texel, so the linear filter doesn't blend in the padding (the
  half-height chroma reached it first: the bottom row was off by 49
  levels). Checked with the test pattern: its frame counter gives the
  frame number, so the bouncing block's rows are known; on every decoder
  the block is where it should be to the row, and the bars' colours are
  within 1–2 levels.
- **The process's Vulkan objects are made once, at startup** (`gpu::init_early`,
  before GPUI starts): FFmpeg's shared device and an instance for the
  fallback path. Streams then create only surfaces, swapchains and (on the
  fallback) devices. With GPUI the loader crashed again (a null call inside
  `vkCreateInstance`) when a stream's renderer created an instance while
  GPUI's wgpu was creating its own, which our lock can't cover. Verified
  with two streams in one run (connect, disconnect from the HUD, connect
  from Recent).
- **They're made as the home window opens**, on a background thread:
  GPUI makes its one Vulkan instance with its first window (another only
  after losing its device), so nothing races it then, and a click on a
  host no longer waits ~0.35 s for them. Measured in the nested KWin,
  Enter on a host to the first picture presented: 549 ms before, 174–267
  ms after (the rest is the window, the handshake and the host starting
  its encoder). Tray-only (hosting) sessions still never make them; a
  connection at startup makes them on the UI thread before any GPUI
  window.
- **Vulkan initialisation is serialised** (`gpu::INIT`). The renderer
  creating its instance while FFmpeg created its own device on the network
  thread crashed in the loader (a null call inside
  `vkEnumerateInstanceExtensionProperties`): 3 of 3 runs, and 0 of 3 with
  the decoder delayed by 2 s.
- Validation (`VK_LAYER_KHRONOS_validation`) reports nothing from the
  renderer. FFmpeg's Vulkan H.264 decoder reports DPB slot errors on the
  host's NVENC intra-refresh stream (the same picture in two reference
  slots), and a few video VUIDs show up for `ffmpeg -hwaccel vulkan` on a
  plain libx264 clip too. The decoded pictures match: captures of the
  zero-copy, NVDEC and software paths show the same clean test pattern.
- Errors: like the Mac app, a self-healing (intra refresh) stream keeps
  decoding for 500 ms after a failure before asking for a keyframe;
  otherwise it asks at once, at most every 100 ms.
- A decoder that can't keep up makes the client skip frames, references
  included, and an intra-refresh stream then stays smeared instead of
  healing; seen with debug builds' hardware paths. Release builds don't
  skip (`skipped 0` in the stats).

### Presentation

- One full-screen triangle with the viewport set to the video's fitted
  rectangle; black bars are the clear colour.
- Lossless tiles: a BGRA image at the stream's size, alpha 1 where a tile
  is set. Dropped tiles are cleared by copying a zeroed 64×64 block; "drop
  all" clears the image. The shader mixes it over the video, sampling only
  within the tile under the pixel (clamped to its texel centres): scaled,
  the linear filter blended in the neighbouring tile, black and
  transparent if empty, and drew a dark line along held tiles' edges (the
  Mac app had it too). Checked full screen at 1.17× with
  `CONTINUUM_TESTPATTERN_STILL=1` (still bars beside the frame counter and
  the bouncing block): dark rows on tile edges every 64 stream pixels
  before, none after.
- Fractional scaling: the swapchain is sized in real pixels and mapped onto
  the logical window size with a viewport (`wp_viewporter`), from
  `wp_fractional_scale_v1`. Without them, the integer buffer scale.
- Overlays: the stats panel (Ctrl+Alt+Shift+S) at the top-left and the HUD
  bar at the top centre. The window thread rasterizes them with fontdue
  (fonts from `fc-match monospace` and `sans-serif`) into premultiplied
  RGBA images and hands them to the render thread as layers, which a
  second, blending pipeline draws over the video. Drawing them where the
  input is handled keeps the HUD's hit areas exactly what's on screen.
- The HUD (the Mac app's controls): the pointer touching the top edge
  shows it, Ctrl+Alt+Shift+M pins it. The host's name, then buttons: the
  display (cycles through them), full screen, stats, lock pointer,
  mute, clipboard sync, disconnect, with hover and on-states. It hides
  600 ms after the pointer moves 24 points below it. Over it, the pointer
  is the local arrow and nothing goes to the host: no motion, presses,
  scrolls, or the releases of presses it took. Verified in the nested KWin
  (below): revealed from the edge, clicked Stats and the display button,
  and the host saw only the reveal motion.
- The host's cursor is our cursor surface (`wl_pointer.set_cursor` with an
  shm buffer, ARGB8888, which is exactly the premultiplied BGRA the host
  sends), scaled like the video with a viewport. With no shape from the
  host, the compositor's default arrow (cursor-shape-v1).

### Input

- Keys: `wl_keyboard` reports evdev codes; `continuum_core::input::evdev`
  (shared with the host, which maps the other way) turns them into HID
  usages. Repeats aren't sent: the host repeats.
- Local shortcuts are Ctrl+Alt+Shift + key (F, 1–9, S, L, A, C, 0, D, Q),
  the Mac's ⌃⌥⌘ set.
- Pointer: absolute positions normalized to the video rectangle. Pointer
  lock (Ctrl+Alt+Shift+L) uses `zwp_locked_pointer_v1` and sends the
  relative-pointer deltas unscaled, as the Mac app does.
- A local shortcut's key release stays local too (it used to reach the
  host as a key-up it never saw pressed).
- Scroll: wheels send `value120` (120 per notch), touchpads send pixels
  (`precise`), both positive = down as Wayland reports them, which is what
  the host expects. Settings: reverse, touchpad speed.
- "Send system shortcuts to the host": keyboard-shortcuts-inhibit on the
  stream surface while it has focus.
- Keyboard focus lost: `ReleaseAll`.

### Keeping the window's shape

xdg-shell has no aspect-ratio hint (X11's WM_NORMAL_HINTS had one), but a
Wayland client picks its own size in answer to a configure, so the stream
window reshapes each proposed size to the video's aspect ("Keep the
window's shape", on by default; not for virtual displays, which follow the
window, nor when maximized, tiled or full screen). The side that leads is
the one that changed most since the compositor's *previous proposal*, not
since our last size: KWin bases every proposal during a drag on the size
when the drag began, so the undragged side never changes in them, and
comparing against our reshaped size made the two sides take turns. Growing
from an edge makes the window larger than proposed on the other side,
which the protocol calls a maximum during `resizing`; mpv's Wayland
backend does the same, and KWin keeps the size we commit. Verified in the
nested KWin by dragging the right edge and the bottom-right corner
(`eis_inject drag X1 Y1 X2 Y2`).

### Reconnecting

A stream the host had admitted that then stops (no packets for the core's
5 s idle timeout, or the host closing the session: a restart, a network
blip, settings applied) isn't ended. The window keeps the last picture
with "Connection to … lost. Reconnecting…" over it, and the app connects
again after 1, 2, 4 and 8 s (each attempt has the core's 5 s of handshake
retries), in the same window: a new client and decoder, the same
presentation, audio restarted on the new client. Refusals and changed host
keys end the stream as before. Verified in the nested KWin by killing the
test host and starting it again: the stream was back a second after the
loss was noticed.

`continuum <host>` opens only the stream; the home window comes when it
ends.

### Testing input end to end

`apps/linux/tests/input_e2e.sh` runs a nested, virtual KWin
(`kwin_wayland --virtual`) on its own session bus, so nothing reaches the
desktop you're using. Every test also points `XDG_CONFIG_HOME`,
`XDG_DATA_HOME`, `XDG_STATE_HOME` and `XDG_CACHE_HOME` into its scratch
directory: a nested KWin saves its output layout, `kwinrc` and shortcuts
when it exits, and before that the tests' KWins wrote them into the
user's own `~/.config` (and read its saved layout: the nested output came
up at 2248×1266, not the size asked for). The services a test's session
bus starts (xdg-desktop-portal, ksecretd) outlive the bus, so each test
ends every process still running with its settings before it finishes;
364 of them had piled up from earlier runs. The app runs full screen in it, streaming a
test-pattern host whose input sink logs every event. `eis_inject` (a
`continuum-host` example) connects to that KWin's EIS interface
(`org.kde.KWin.EIS.RemoteDesktop.connectToEIS`, as krdp does) and moves,
clicks, types a, Shift+b and Enter, scrolls a wheel notch and 15 px,
presses Ctrl+Alt+Shift+S (local), then locks the pointer and moves it
relatively. The host must log exactly the matching HID usages, buttons,
scrolls and relative moves, and nothing for the local shortcuts. It
passes.

Audio was checked with the test pattern's own audio
(`CONTINUUM_TESTPATTERN_AUDIO=tone` or `silence`: Opus frames every
10 ms while a viewer listens). The probe read the tone at its −20 dBFS
peak; the app played the silence through PipeWire with no underruns or
concealment. cpal reports when each callback's samples will play: with
the device's default 512-frame callbacks, 22–24 ms later; with 240-frame
(5 ms) callbacks, 9.5–11 ms, which the app now asks for (falling back to
the default if refused; `CONTINUUM_AUDIO_FRAMES` overrides it, 0 = the
default). 128 frames gained 3 ms more for twice the wakeups. The app
logs the figure once per stream.

`apps/linux/tests/clipboard_e2e.sh` runs two nested KWins: one for a
test-pattern host using that session's clipboard
(`CONTINUUM_TESTPATTERN_CLIPBOARD`, the host's `ext_data_control_v1`
clipboard), one for the app streaming it. Text copied on either side
(the `wl_copy` example) must paste on the other (`wl_paste`). It passes,
both ways.

`apps/linux/tests/hosting_e2e.sh` does the same for hosting, with
stand-in notification and tray servers on that session bus
(`fake_notifyd.py`, which clicks "Accept new viewers", and
`fake_sniwatcher.py`), a stub `systemctl` (so a host service you run
isn't seen) and the app hosting the test pattern through
`CONTINUUM_HOST_BIN`. The `probe` example connects unpaired and is
turned away; the notification's button pairs its second try. It checks
both notifications, the pairing, Accept new viewers turning itself off,
the tray menu, and a single tray registration through quitting. It
passes.

### Hosting

`host_service.rs` mirrors the Mac app's `HostService`:

- With "Allow connections to this PC" on, `continuum-host` runs as a child
  with `CONTINUUM_EXIT_WITH_PARENT=1`, from `CONTINUUM_HOST_BIN`, next to
  `continuum`, or on `PATH`. It restarts with backoff (1 s doubling to 30 s)
  if it exits. Settings changes restart it once no viewer is connected.
- Its log lines (`RUST_LOG_STYLE=never`) drive the state, the viewers, the
  last refused viewer and the fingerprint, which is also read from
  `host.key` up front.
- Accept new viewers passes `--pair` and turns itself off once the viewer
  that paired disconnects. Paired viewers can be forgotten; the host
  restarts to reload its trust store.
- **The systemd service keeps working.** While `continuum-host.service` is
  active (`--install-service`), it is this PC's host: the app doesn't
  start a second one (it couldn't bind the port), shows "Hosting through
  the systemd service", and follows its journal (`journalctl -f -o cat`)
  for viewers and refusals. The service keeps its own options.
- Open at login writes an XDG autostart entry that runs
  `continuum --background` (tray only when hosting is on).
- While streaming, the tray item (shown then too) has the Mac Stream
  menu's controls: the host's displays (a radio group), full screen, stats,
  pointer lock, mute, clipboard sync, reset zoom, disconnect
  (Cancel while connecting). The window thread reports full screen, stats
  and pointer lock back for the checkmarks.
- The tray item appears while hosting is on: status and viewers, a refused
  viewer with a shortcut to accept new ones, Accept New Viewers, this PC's
  fingerprint and address (click to copy), Open Continuum, Hosting
  Settings…, Host Log, Stop Hosting, Quit. Closing the home window keeps
  the app running while hosting or streaming. Checked without a panel: a
  stand-in StatusNotifierWatcher on a test session bus records the
  registration, and `gdbus call … com.canonical.dbusmenu.GetLayout` dumps
  the menu (both sections, radio and check states, while the app streamed
  from its own test host). That found the item registering again while
  quitting (a status update after quit removed it); quitting now stops
  tray updates.
- Desktop notifications (org.freedesktop.Notifications, through
  notify-rust, already in the tree for GPUI) when a viewer starts
  streaming this PC, and when an unpaired one is turned away, with an
  "Accept new viewers" button; not for what was already so when the app
  started. Settings → Hosting can turn them off. Checked in the nested
  KWin with a stand-in notification server that clicks the button: the
  refused probe viewer's second try was paired and admitted, and Accept
  new viewers turned itself off when it left.
- Every window has the app id `dev.continuum.Continuum` (GPUI's through
  `WindowOptions::app_id`, the stream window's through xdg-shell), and
  `continuum --install-desktop-file` (or Settings → About) writes the
  matching launcher entry and icon under `~/.local/share`, so KDE shows the
  app's name and icon for its windows.
- One app per user (`flock` on `linux-app.lock`): a second one would start
  a second host on the same port.
- Virtual display: Settings → Hosting runs `continuum-host
  --install-desktop-file` for KWin's permission, then restarts the host
  once idle.

### On-screen timing

The stats' "shown" figures are when frames reached the screen:
`wp_presentation` feedback, requested by the render thread just before
each new picture's present (Wayland proxies work from any thread; the
request goes out ahead of the driver's commit) and answered on the window
thread with the scanout time (CLOCK_MONOTONIC, the clock `now_us` counts
from). `vkWaitForPresentKHR` would have needed extra device features on
FFmpeg's device and, because it and `vkQueuePresentKHR` both need the
swapchain externally synchronized, a lock that blocks presents while
waiting.

On the development PC (loopback, test pattern 1080p144 H.264, zero-copy
decode), from decode to the start of scanout:

| Where | Present mode | decoded→shown (p95) | capture→shown |
|---|---|---|---|
| Window, 4K 60 Hz HDR display | MAILBOX | 14.0 ms (16.2) | 17.8 ms |
| Window, 4K 60 Hz HDR display | FIFO (Smooth presentation) | 36.2 ms | 40.1 ms |
| Full screen, 1440p 144 Hz | MAILBOX | 11.2 ms (11.9) | 15.1 ms |
| Full screen, 1440p 144 Hz | IMMEDIATE (tearing) | 2.3 ms (2.6) | 6.3 ms |

So full screen presents IMMEDIATE by default ("Lowest latency in full
screen", Settings → Display): KWin flips each frame as it arrives instead
of compositing it at the next refresh. The Vulkan driver itself gives
IMMEDIATE presents the `wp_tearing_control` async hint; creating our own
tearing control for the surface as well is a protocol error ("Surface
already has a wp_surface_tearing_control_v1"), which closed the window's
connection. Motion can tear; turning the setting off goes back to MAILBOX.

In a window, IMMEDIATE doesn't help: in the nested KWin (virtual 120 Hz
output, window 1911×1075), decoded→shown was 13.4 ms (p95 17.0) with
MAILBOX and with IMMEDIATE alike, two runs each. A window's frames wait
for KWin to composite them (about 1.6 refreshes), whichever way they're
presented; only full screen skips that.

### Frame timing

"Align frames to this display" (Settings → Display, experimental, as on
the Mac): four times a second the window reports the display's refresh
period and next refresh (from the last presentation feedback's time and
refresh) and the 90th percentile of capture → decoded, with
`Client::display_timing`. Verified that the reports go out (6945 µs
periods on the 144 Hz display).

### Measured

Loopback on the development PC (RTX 3060 presenting, Radeon 610M iGPU for
VAAPI; KDE Plasma 6.8 Wayland), release builds, test pattern host at
1920×1080@144 (NVENC: H.264 with intra refresh at 40 Mbps, or HEVC),
viewer window 1280×800, MAILBOX, 144 fps, nothing lost or skipped.
"capture→present" is host capture to `vkQueuePresentKHR` returning, not
to light on the screen; "received" is host capture to the frame being
complete here, mostly the host's encode.

| Decoder | Codec | Decode | Received | Capture→present (p95) |
|---|---|---|---|---|
| Vulkan, zero-copy | H.264 | on the GPU | 4.6 ms | 4.9 ms (5.5) |
| NVDEC + copy | H.264 | 3.2 ms | 5.2 ms | 8.9 ms (9.7) |
| VAAPI (610M) + copy | H.264 | 3.3 ms | 5.0 ms | 8.9 ms (9.7) |
| Software | H.264 | 1.0 ms | 5.3 ms | 6.6 ms (7.4) |
| Vulkan, zero-copy | HEVC | on the GPU | 4.3 ms | 4.6 ms (5.1) |
| NVDEC + copy | HEVC | 1.8 ms | 4.2 ms | 6.6 ms (7.6) |
| VAAPI (610M) + copy | HEVC | 1.9 ms | 3.9 ms | 6.2 ms (7.0) |
| Software | HEVC | 2.3 ms | 4.5 ms | 7.2 ms (7.8) |

Zero-copy presents 0.3–0.5 ms after the frame is complete, decode
included. The copy paths' numbers varied between runs (NVDEC H.264 was
5.9 ms in an earlier run), the zero-copy ones much less. The VAAPI rows
most likely ran nvidia-vaapi-driver, not the 610M: this PC sets
`LIBVA_DRIVER_NAME=nvidia`, which libva applies to any device.

NVDEC and VAAPI pictures handed to the renderer's GPU, against copying
them through memory (`CONTINUUM_DEBUG_DOWNLOAD=1`), full screen in the
nested KWin (1920×1080 at 60 Hz, so the host encodes about 67 fps), test
pattern at 1080p, 9 one-second stats each. "Decode" is the decode call,
handing over included; for the 610M rows it renders too
(`CONTINUUM_VULKAN_DEVICE`, `LIBVA_DRIVER_NAME=radeonsi`):

| Decoder | Codec | Decode | Capture→present (p95) |
|---|---|---|---|
| Vulkan, zero-copy | H.264 | 0.10 ms (queued) | 8.2 ms (11.5) |
| NVDEC, copied on the GPU | H.264 | 1.40 ms | 9.3 ms (12.6) |
| NVDEC + copy | H.264 | 1.89 ms | 10.2 ms (13.4) |
| VAAPI (610M), mapped | H.264 | 2.04 ms | 10.1 ms (13.4) |
| VAAPI (610M) + copy | H.264 | 3.41 ms | 11.7 ms (14.8) |
| VAAPI (nvidia-vaapi-driver), mapped | H.264 | 3.47 ms | 11.5 ms (14.7) |
| VAAPI (nvidia-vaapi-driver) + copy | H.264 | 2.18 ms | 10.3 ms (13.5) |
| Vulkan, zero-copy | HEVC | 0.10 ms (queued) | 10.5 ms (13.8) |
| NVDEC, copied on the GPU | HEVC | 1.30 ms | 10.9 ms (14.3) |
| NVDEC + copy | HEVC | 2.09 ms | 11.3 ms (14.5) |
| VAAPI (610M), mapped | HEVC | 2.63 ms | 13.6 ms (17.5) |
| VAAPI (610M) + copy | HEVC | 4.04 ms | 15.0 ms (19.0) |
| VAAPI (nvidia-vaapi-driver), mapped | HEVC | 4.47 ms | 13.5 ms (16.6) |
| VAAPI (nvidia-vaapi-driver) + copy | HEVC | 2.44 ms | 11.6 ms (14.8) |

Handing over saves 0.5–0.8 ms of NVDEC's decode call and 1.4 ms of the
610M's. nvidia-vaapi-driver's surfaces cost 1.3–2 ms more to map than to
copy, so VAAPI on an NVIDIA renderer copies (NVDEC comes first there
anyway).

### AV1

AV1 frames pass through the core unchanged (OBUs, no start codes to
split; `AccessUnit::obu`), and hardware decoding uses FFmpeg's own AV1
decoder (libdav1d, the default, can't). The development PC's GPU has no
AV1 encoder, so the host falls back to `libsvtav1`, with
`pred-struct=1:irefresh-type=2:rtc=1`: low-delay prediction (SVT-AV1 4.x
refuses capped rate control without it), closed-GOP key frames (its
default forward key frames force 4 hierarchical levels, which low-delay
CBR can't do: "Unexpected temporal_layer - RPS for LD CBR HL2", and the
encoder stalled after the first key frame), and its real-time mode (1.7
ms less capture→delivered). Test pattern at 1080p144: 144 fps at the
probe, 5.2 ms capture→delivered; in the app full screen, decoded with
Vulkan zero-copy at the nested display's rate, no losses or decode
errors, 10.1 ms capture→present (p95 14.3), most of it the software
encode.

### Next

- **Direct scanout of decoded frames:** full screen already skips KWin's
  compositing (KWin only flips with tearing when it scans our buffer out
  directly: 2.3 ms decoded → shown above). Putting the decoded frame
  itself on a plane (a `linux-dmabuf` subsurface) would also skip our
  render pass, about 0.3 ms.

## Trust model

- Each install has a persistent X25519 static key (`~/.config/continuum/identity.key`).
- The viewer pins the host key on first connect (TOFU) and refuses on mismatch.
- The host keeps an allow-list of viewer keys; unknown viewers must be approved
  (`--approve` prompt, or `--trust-any` for development).

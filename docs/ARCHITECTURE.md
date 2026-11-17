# Continuum — architecture

Local-first, ultra-low-latency remote desktop. No cloud, no accounts: hosts are
discovered on the LAN over mDNS and peers authenticate each other with pinned
Noise static keys.

Initial targets: **host on Wayland Linux**, **viewer on macOS**.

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
| `crates/continuum-host` | Host binary. Capture sources (`testpattern`, `portal` on Linux), FFmpeg encoder, input sinks, UDP server. |
| `crates/continuum-viewer-ffi` | `staticlib` exposing a C ABI (`include/continuum.h`) to the Swift viewer. Owns the socket + network thread. |
| `viewer-macos/` | SwiftPM app: decode, render, input capture. |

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
- **KeyframeRequest**, **Feedback** (loss/jitter stats → host adapts bitrate
  and FEC ratio), **Ping/Pong** (RTT + clock offset).

Reliable control messages carry a sequence number and are retransmitted until
acked.

### Loss handling

1. FEC recovers scattered loss without retransmit (parity ratio default 10%,
   min 1 shard). It can't help with Wi-Fi blackouts (see below).
2. **Intra refresh (default, H.264):** the encoder repaints a band of each
   frame as intra, so a full wave completes every `--refresh-period` frames
   (default 30). Frames carry `frame_flags::REFRESH`. After a lost frame the
   viewer keeps decoding: the damage is visible briefly and the next wave
   clears it, with no freeze and no keyframe spike. The viewer sends a soft
   `RefreshRequest`, and the host then guarantees a full wave, re-encoding the
   last frame if the screen is static. If decoding stays broken for more than
   500 ms, the viewer escalates to a keyframe request. Encoders: NVENC, x264,
   x265.
3. **Keyframe recovery** (HEVC, VideoToolbox/VAAPI encoders, or
   `--recovery keyframe`): the viewer stops feeding the decoder and requests
   an IDR, and decoding resumes at the next keyframe.

Why intra refresh is H.264-only: VideoToolbox conceals missing references in
H.264 and keeps decoding, but rejects every HEVC frame after a loss until the
next IDR (measured: ~32 decode errors per loss). That would make intra
refresh worse than keyframes. Reference-frame invalidation (NVENC
`nvEncInvalidateRefFrames`, not exposed by FFmpeg) would make HEVC
recoverable too.

`CONTINUUM_TEST_DROP=<every_ms>:<for_ms>` on the viewer drops all video for
`for_ms` once per `every_ms`, for testing recovery.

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
- **TODO (AMD/Intel):** `DRM_PRIME` → `VAAPI` mapping + `scale_vaapi` to NV12.
- Encoding is capped at `--fps` even when the compositor delivers at display
  refresh. The newest frame of a burst is always encoded once its slot comes due.
- Encoder settings: no B-frames, `low_delay`/`ull` tuning, infinite GOP with
  keyframes on request, CBR with a 2-frame VBV (keyframes stay small).

Measured on an RTX 3060 at 4720×3840 (two monitors): encode 36 ms → 9.5 ms and
capture → received 65 ms → ~22 ms after switching to zero-copy, with GPU
import ~2.5 ms.

## Direct NVENC and progressive frames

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
- **Presentation:** presents happen on a dedicated render thread with
  latest-wins handoff, `displaySyncEnabled = false`, and frames skipped while
  the window is occluded.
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

- Preferred: RemoteDesktop portal → libei (`reis`) — works on GNOME ≥ 45 and KDE ≥ 6.1 without root.
- Fallback: `/dev/uinput` virtual keyboard/mouse (wlroots compositors like Sway/Hyprland; needs `input` group or a udev rule).

## Trust model

- Each install has a persistent X25519 static key (`~/.config/continuum/identity.key`).
- The viewer pins the host key on first connect (TOFU) and refuses on mismatch.
- The host keeps an allow-list of viewer keys; unknown viewers must be approved
  (`--approve` prompt, or `--trust-any` for development).

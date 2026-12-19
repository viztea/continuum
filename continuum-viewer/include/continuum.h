// C API for the Continuum viewer core (libcontinuum_viewer.a).
// Mirrors continuum-viewer/src/lib.rs — keep in sync.
//
// Threading: callbacks fire on the client's network thread. cn_send_* may be
// called from any thread. cn_client_free must not be called from a callback.
// All *_us timestamps use cn_now_us()'s clock.

#ifndef CONTINUUM_H
#define CONTINUUM_H

#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

typedef struct CnClient CnClient;

enum { CN_CODEC_H264 = 1, CN_CODEC_HEVC = 2, CN_CODEC_AV1 = 3 };
enum { CN_STATE_CONNECTING = 0, CN_STATE_CONNECTED = 1, CN_STATE_DISCONNECTED = 2, CN_STATE_FAILED = 3 };
enum { CN_BUTTON_LEFT = 1, CN_BUTTON_RIGHT = 2, CN_BUTTON_MIDDLE = 3, CN_BUTTON_BACK = 4, CN_BUTTON_FORWARD = 5 };

typedef struct {
  uint8_t codec;
  bool keyframe;
  bool recovered;            // FEC reconstructed missing shards
  bool refresh;              // self-healing stream (intra refresh): keep
                             // decoding after a loss, damage heals by itself
  uint32_t frame_id;
  // Raw parameter-set NAL units (H.264: SPS, PPS; HEVC: VPS, SPS, PPS). Empty
  // on non-keyframes.
  const uint8_t *const *param_sets;
  const size_t *param_set_sizes;
  size_t param_set_count;
  // Remaining NAL units, each prefixed by a 4-byte big-endian length (AVCC/HVCC).
  const uint8_t *data;
  size_t len;
  uint64_t capture_local_us; // host capture time on our clock; 0 until clocks sync
  uint64_t first_shard_us;
  uint64_t completed_us;
} CnFrame;

typedef struct {
  uint8_t codec;
  uint16_t width;
  uint16_t height;
  uint16_t fps;
} CnStreamConfig;

// One of the host's displays, in host desktop coordinates.
typedef struct {
  uint32_t id;
  int32_t x;
  int32_t y;
  uint32_t width;
  uint32_t height;
  const char *name; // UTF-8; valid only during the callback
  bool is_virtual;  // follows the viewer's size (cn_send_viewer_size)
} CnDisplay;

typedef struct {
  uint32_t serial;
  uint16_t width;
  uint16_t height;
  uint16_t hot_x;
  uint16_t hot_y;
  const uint8_t *bgra; // premultiplied BGRA, top-down, width*4 bytes per row
  size_t len;
} CnCursorShape;

typedef struct {
  void *ctx;
  void (*on_state)(void *ctx, int32_t state, const char *message);
  void (*on_config)(void *ctx, const CnStreamConfig *config);
  // Pointers inside `frame` are only valid during the call.
  void (*on_frame)(void *ctx, const CnFrame *frame);
  // The host's displays and the one being streamed. Sent on connect and after
  // every switch.
  void (*on_displays)(void *ctx, const CnDisplay *displays, size_t count, uint32_t active);
  // Host cursor drawn locally (the host captures without it). Shapes arrive
  // only on change; `bgra` is valid only during the call.
  void (*on_cursor_shape)(void *ctx, const CnCursorShape *shape);
  // `visible` false = host hid the cursor or it's on another display. x/y are
  // normalized to the streamed display.
  void (*on_cursor_state)(void *ctx, uint32_t serial, bool visible, float x, float y);
  // Host clipboard changed: kind 1 = UTF-8 text (not NUL-terminated), 2 = PNG.
  void (*on_clipboard)(void *ctx, uint8_t kind, const uint8_t *data, size_t len);
  // Lossless tile: exact BGRA pixels (tightly packed, valid only during the
  // call) for the w x h region at (x, y) of the stream. Draw them instead of
  // the video there until dropped. Set (with on_drop_tiles) to ask the host
  // for tiles.
  void (*on_tile)(void *ctx, uint32_t x, uint32_t y, uint32_t w, uint32_t h, const uint8_t *bgra);
  // Stop drawing tiles: `count` (column, row) byte pairs of 64 px tiles, or
  // all of them when `tiles` is NULL. Comes before the frame that changes them.
  void (*on_drop_tiles)(void *ctx, const uint8_t *tiles, size_t count);
  // Debug overlay (after cn_set_debug_regions): where and why the host encoded
  // the frame delivered next. kind: 0 changed, 1 sharpened (refinement), 2
  // refresh wave, 3 keyframe. The frame is cols x rows cells of `cell` px;
  // `runs` holds `count` (row, first column, length) triples, none meaning the
  // whole frame. Valid only during the call.
  void (*on_regions)(void *ctx, uint32_t frame_id, uint8_t kind, uint32_t cell, uint32_t cols,
                     uint32_t rows, const uint16_t *runs, size_t count);
  // Content moved (scrolling), before the frame that shows it: shift the tile
  // pixels in columns x .. x + w so rows y .. y + h show what rows
  // y - dy .. y + h - dy showed (they may overlap). Then, of the tiles those
  // rows overlap, draw exactly the keep_count (column, row) byte pairs in
  // `keep` and drop the drop_count in `drop` (valid only during the call).
  // Set it to have the host move tiles with scrolled content instead of
  // dropping them.
  void (*on_move_tiles)(void *ctx, uint32_t x, uint32_t y, uint32_t w, uint32_t h, int32_t dy,
                        const uint8_t *keep, size_t keep_count, const uint8_t *drop,
                        size_t drop_count);
} CnCallbacks;

typedef struct {
  uint64_t rtt_us;
  float fps;
  float mbps;
  uint32_t frames_lost;
  uint32_t frames_recovered;
  uint32_t frames_skipped;
  uint64_t network_latency_us; // host capture → frame fully received
  uint64_t assembly_us;        // first shard → frame complete
  float audio_buffered_ms;     // host audio jitter buffer level (0: no audio)
  float audio_target_ms;       // its current target
  uint32_t audio_concealed;    // lost audio packets concealed (total)
  uint32_t audio_recovered;    // lost audio packets restored from redundancy
  uint32_t audio_underruns;    // output ran dry (total)
  uint32_t target_kbps;        // host's adaptive video bitrate target (0: unknown)
} CnStats;

// The host's side of the pipeline, as it reports it about once a second.
typedef struct {
  char encoder[49];       // NUL-terminated, e.g. "NVENC HEVC" or "h264_vaapi"
  float fps;              // frames encoded per second (0: the screen is still)
  uint32_t encode_avg_us; // encode time per frame
  uint32_t encode_max_us;
  uint32_t wait_avg_us;   // new frames: capture → encode start
  uint32_t send_max_us;   // encode done → last datagram out
  float fec_percent;      // FEC parity as a share of the data
  uint32_t keyframes;     // in the report's window
} CnHostStats;

// `addr` is "host:port". `config_dir` may be NULL (default: ~/Library/Application
// Support/continuum on macOS). Returns NULL if the address can't be resolved.
CnClient *cn_client_connect(const char *addr, const char *config_dir, CnCallbacks callbacks);
void cn_client_free(CnClient *client);

void cn_send_key(const CnClient *client, uint16_t hid_usage, bool down);
void cn_send_button(const CnClient *client, uint8_t button, bool down);
void cn_send_motion_abs(const CnClient *client, float x, float y);
void cn_send_motion_rel(const CnClient *client, float dx, float dy);
// Positive dy scrolls content down. precise: pixel deltas; else 120 per notch.
void cn_send_scroll(const CnClient *client, float dx, float dy, bool precise);
void cn_release_all(const CnClient *client);
void cn_request_keyframe(const CnClient *client);
// Switch the streamed display (id from on_displays).
void cn_select_display(const CnClient *client, uint32_t id);
// Host audio, 48 kHz: fill `frames` samples into planar left/right buffers
// (silence when none). Callable from the audio render thread.
void cn_audio_read(const CnClient *client, float *left, float *right, size_t frames);
// Send local clipboard content to the host (copied): kind 1 = UTF-8 text (up
// to 512 KiB), 2 = PNG image (up to 16 MiB). Sent in the background.
void cn_send_clipboard(const CnClient *client, uint8_t kind, const uint8_t *data, size_t len);
// Same as cn_send_clipboard with kind 1.
void cn_send_clipboard_text(const CnClient *client, const uint8_t *text, size_t len);
// Clipboard sync on/off for this session (both directions).
void cn_set_clipboard_sync(const CnClient *client, bool enabled);
// Mute (host stops capturing/sending) or unmute host audio.
void cn_set_audio_enabled(const CnClient *client, bool enabled);
// Reset the host desktop's zoom (KWin Zoom effect).
void cn_reset_zoom(const CnClient *client);
// Ask the host for exact pixels (lossless tiles) over the whole screen now,
// e.g. before a screenshot.
void cn_sharpen_all(const CnClient *client);
// Debug overlay: ask the host where and why it encodes each frame
// (on_regions), or stop. Kept across reconnects.
void cn_set_debug_regions(const CnClient *client, bool enabled);

// Why lossless tiles were dropped, since connecting (a debug panel).
typedef struct {
  uint32_t all_lost;    // all of them: a frame was lost
  uint32_t all_host;    // all of them: the host said so (keyframe, recovery)
  uint32_t all_stream;  // all of them: a new stream (size or display changed)
  uint32_t tiles;       // single tiles a frame changed (or a move dropped)
  uint32_t moved;       // tiles kept by moves (scrolling) instead of dropped
} CnTileDrops;
void cn_get_tile_drops(const CnClient *client, CnTileDrops *out);
// The viewer's video area in pixels plus backing scale; the host sizes its
// virtual display to it. Send on connect and (debounced) on every change.
// refresh_hz: the viewer screen's refresh rate (0 = unknown); a virtual display
// runs at it.
void cn_send_viewer_size(const CnClient *client, uint32_t width, uint32_t height, float scale,
                         uint16_t refresh_hz);
void cn_report_decode_time(const CnClient *client, uint64_t micros);
// Frame timing: this display's refresh period, its next refresh (cn_now_us
// clock) and capture -> ready-to-present (a high percentile). Call a few times
// a second while frame timing is on.
void cn_report_display_timing(const CnClient *client, uint32_t period_us, uint64_t next_vsync_us,
                              uint32_t ready_us);
void cn_get_stats(const CnClient *client, CnStats *out);
// The host's latest report; false from a host that doesn't send them, or
// when none came in the last 3 s.
bool cn_get_host_stats(const CnClient *client, CnHostStats *out);
uint64_t cn_now_us(void);

#ifdef __cplusplus
}
#endif

#endif

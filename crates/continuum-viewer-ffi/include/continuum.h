// C API for the Continuum viewer core (libcontinuum_viewer.a).
// Mirrors crates/continuum-viewer-ffi/src/lib.rs — keep in sync.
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

typedef struct {
  void *ctx;
  void (*on_state)(void *ctx, int32_t state, const char *message);
  void (*on_config)(void *ctx, const CnStreamConfig *config);
  // Pointers inside `frame` are only valid during the call.
  void (*on_frame)(void *ctx, const CnFrame *frame);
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
} CnStats;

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
void cn_report_decode_time(const CnClient *client, uint64_t micros);
void cn_get_stats(const CnClient *client, CnStats *out);
uint64_t cn_now_us(void);

#ifdef __cplusplus
}
#endif

#endif

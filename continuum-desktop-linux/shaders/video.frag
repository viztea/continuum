#version 450
// YCbCr -> RGB (matrix and range from push constants), then lossless tiles
// drawn over the video where they're set (alpha 1).

layout(location = 0) in vec2 uv;
layout(location = 0) out vec4 color;

layout(set = 0, binding = 0) uniform sampler2D luma;
layout(set = 0, binding = 1) uniform sampler2D cb;  // CbCr when interleaved
layout(set = 0, binding = 2) uniform sampler2D cr;
layout(set = 0, binding = 3) uniform sampler2D tiles;

layout(push_constant) uniform Params {
  vec4 r;  // rows of a 3x4 matrix applied to (Y, Cb, Cr, 1)
  vec4 g;
  vec4 b;
  int interleaved;
  int use_tiles;
  vec2 crop;  // the part of the planes the picture covers
} p;

// continuum_core::wire::tiles::SIZE
const int TILE = 64;

void main() {
  // Within the picture: the linear filter would blend in the padding
  // below it (and the chroma's half-size rows reach it first).
  vec2 v = uv * p.crop;
  vec2 vy = min(v, p.crop - 0.5 / vec2(textureSize(luma, 0)));
  vec2 vc = min(v, p.crop - 0.5 / vec2(textureSize(cb, 0)));
  float y = texture(luma, vy).r;
  vec2 c = p.interleaved != 0 ? texture(cb, vc).rg : vec2(texture(cb, vc).r, texture(cr, vc).r);
  vec4 ycc = vec4(y, c, 1.0);
  vec3 rgb = clamp(vec3(dot(p.r, ycc), dot(p.g, ycc), dot(p.b, ycc)), 0.0, 1.0);
  if (p.use_tiles != 0) {
    // Only within the tile under this pixel: scaled, the linear filter
    // would blend in the neighbouring tile's texels (alpha 0 and black if
    // never set, old pixels if dropped) and draw a dark line along the edge.
    vec2 size = vec2(textureSize(tiles, 0));
    ivec2 tile = ivec2(uv * size) / TILE;
    vec2 lo = (vec2(tile * TILE) + 0.5) / size;
    vec2 hi = (min(vec2((tile + 1) * TILE), size) - 0.5) / size;
    vec4 t = texture(tiles, clamp(uv, lo, hi));
    rgb = mix(rgb, t.rgb, t.a);
  }
  color = vec4(rgb, 1.0);
}

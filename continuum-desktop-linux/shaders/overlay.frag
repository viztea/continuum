#version 450
// The stats overlay: premultiplied RGBA, blended over the video.

layout(location = 0) in vec2 uv;
layout(location = 0) out vec4 color;

layout(set = 0, binding = 0) uniform sampler2D overlay;

void main() {
  color = texture(overlay, uv);
}

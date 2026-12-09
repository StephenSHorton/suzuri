// One instanced quad per fill or glyph. A glyph samples its slot in the R8
// atlas (coverage) and takes its colour; a fill (glyph 0xffff) is solid.
// Bit 30 of glyph marks a wide glyph: two slots side by side.
struct U { screen: vec2<f32>, slot: vec2<f32>, atlas: vec2<f32>, cols: f32, _p: f32 };
@group(0) @binding(0) var<uniform> u: U;
@group(0) @binding(1) var t: texture_2d<f32>;
@group(0) @binding(2) var s: sampler;
struct I { @location(0) pos: vec2<f32>, @location(1) size: vec2<f32>, @location(2) glyph: u32, @location(3) color: u32 };
struct O {
  @builtin(position) p: vec4<f32>,
  @location(0) uv: vec2<f32>,
  @location(1) c: vec4<f32>,
  @location(2) @interpolate(flat) solid: u32,
};
@vertex fn vs(@builtin(vertex_index) vi: u32, i: I) -> O {
  var corners = array<vec2<f32>, 6>(vec2(0., 0.), vec2(1., 0.), vec2(0., 1.), vec2(0., 1.), vec2(1., 0.), vec2(1., 1.));
  let c = corners[vi];
  let px = i.pos + c * i.size;
  var o: O;
  o.p = vec4<f32>(px.x / u.screen.x * 2. - 1., 1. - px.y / u.screen.y * 2., 0., 1.);
  let gi = i.glyph & 0xffffu;
  let span = select(1.0, 2.0, ((i.glyph >> 30u) & 1u) == 1u);
  let cols = u32(u.cols);
  let g = vec2<f32>(f32(gi % cols), f32(gi / cols));
  o.uv = (g + c * vec2<f32>(span, 1.0)) * u.slot / u.atlas;
  o.c = unpack4x8unorm(i.color);
  o.solid = select(0u, 1u, gi == 0xffffu);
  return o;
}
@fragment fn fs(o: O) -> @location(0) vec4<f32> {
  if (o.solid == 1u) { return o.c; }
  let a = textureSampleLevel(t, s, o.uv, 0.0).r;
  return vec4<f32>(o.c.rgb, o.c.a * a);
}

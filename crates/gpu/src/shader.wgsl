// One instanced quad per fill or glyph. A glyph samples its slot in the R8
// atlas (coverage) and takes its colour; a fill (glyph 0xffff) is solid.
// Bit 30 of glyph spans two slots side by side: a wide glyph, and every
// narrow one too (its overhang, as an italic's, goes on into the next cell). Bit 29 marks
// a shade (░▒▓): a fill inked as a checkerboard of squares glyph & 0xffff
// pixels wide, from the quad's top left (the page's shade()). Bit 28 marks
// a colour glyph (emoji): its slot is in the RGBA atlas (same slot size and
// columns, straight alpha) and it is drawn as it is, not tinted. Bit 27
// marks a pane corner: the quad is the corner's square (as wide as the
// radius) and is inked in its colour (the page's) outside the pane's arc,
// antialiased, so the square fill under it ends on the page's curve. Its
// low 2 bits say which corner (1 right, 2 bottom), bits 2-15 how far in
// from the square's outer edge the arc runs, in 16ths of a pixel.
// Fills and shades are placed on whole device pixels by the builder, so
// neighbouring cells share their edges exactly; they never touch the atlas.
struct U { screen: vec2<f32>, slot: vec2<f32>, atlas: vec2<f32>, catlas: vec2<f32>, cols: f32, _p0: f32, _p1: f32, _p2: f32 };
@group(0) @binding(0) var<uniform> u: U;
@group(0) @binding(1) var t: texture_2d<f32>;
@group(0) @binding(2) var s: sampler;
@group(0) @binding(3) var tc: texture_2d<f32>;
struct I { @location(0) pos: vec2<f32>, @location(1) size: vec2<f32>, @location(2) glyph: u32, @location(3) color: u32 };
struct O {
  @builtin(position) p: vec4<f32>,
  @location(0) uv: vec2<f32>,
  @location(1) c: vec4<f32>,
  // 0 glyph, 1 solid, 2 shade, 3 colour glyph, 4 corner.
  @location(2) @interpolate(flat) kind: u32,
  @location(3) @interpolate(flat) origin: vec2<f32>,
  @location(4) @interpolate(flat) step: f32,
};
@vertex fn vs(@builtin(vertex_index) vi: u32, i: I) -> O {
  var corners = array<vec2<f32>, 6>(vec2(0., 0.), vec2(1., 0.), vec2(0., 1.), vec2(0., 1.), vec2(1., 0.), vec2(1., 1.));
  let c = corners[vi];
  let px = i.pos + c * i.size;
  var o: O;
  o.p = vec4<f32>(px.x / u.screen.x * 2. - 1., 1. - px.y / u.screen.y * 2., 0., 1.);
  let gi = i.glyph & 0xffffu;
  let span = select(1.0, 2.0, ((i.glyph >> 30u) & 1u) == 1u);
  let shade = ((i.glyph >> 29u) & 1u) == 1u;
  let colour = ((i.glyph >> 28u) & 1u) == 1u;
  let cols = u32(u.cols);
  let g = vec2<f32>(f32(gi % cols), f32(gi / cols));
  o.uv = (g + c * vec2<f32>(span, 1.0)) * u.slot / select(u.atlas, u.catlas, colour);
  o.c = unpack4x8unorm(i.color);
  o.kind = select(select(select(0u, 3u, colour), 1u, gi == 0xffffu), 2u, shade);
  o.origin = i.pos;
  o.step = f32(max(gi, 1u));
  if (((i.glyph >> 27u) & 1u) == 1u) {
    // The arc's centre is the square's inner corner; its radius the
    // square's side less the inset.
    let side = vec2<f32>(f32(gi & 1u), f32((gi >> 1u) & 1u));
    o.kind = 4u;
    o.origin = i.pos + i.size * (vec2<f32>(1.0, 1.0) - side);
    o.step = i.size.x - f32(gi >> 2u) / 16.0;
  }
  return o;
}
@fragment fn fs(o: O) -> @location(0) vec4<f32> {
  if (o.kind == 1u) { return o.c; }
  if (o.kind == 2u) {
    // p.xy is the pixel's centre; origin is whole pixels.
    let q = vec2<i32>(floor((o.p.xy - o.origin) / o.step));
    if (((q.x + q.y) & 1) != 0) { discard; }
    return o.c;
  }
  if (o.kind == 4u) {
    let a = clamp(length(o.p.xy - o.origin) - o.step + 0.5, 0.0, 1.0);
    if (a <= 0.0) { discard; }
    return vec4<f32>(o.c.rgb, o.c.a * a);
  }
  if (o.kind == 3u) {
    let e = textureSampleLevel(tc, s, o.uv, 0.0);
    return vec4<f32>(e.rgb, e.a * o.c.a);
  }
  let a = textureSampleLevel(t, s, o.uv, 0.0).r;
  return vec4<f32>(o.c.rgb, o.c.a * a);
}

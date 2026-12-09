// How rain (rain.js) lies over the terminal. On the page painter the panes'
// pixels are in the page, so the canvas blends with them: screen on a dark
// background, multiply on a light one, and the text under a glyph never
// loses contrast. With native painting (html.gpu) the panes are clear in
// the page and the cells are drawn under the whole webview, so CSS blending
// has nothing to blend with: the system lays the page over the cells by
// alpha. There rain draws plainly at a lower strength, as the cursor does
// (style.css), so a glyph over text dims it less.

export const STRENGTH = 0.55
export const NATIVE_STRENGTH = 0.4

// bg: the terminal's background {r, g, b} (or null); native: html.gpu;
// level: Go's shell_matrix_opacity as 0-1. The canvas's mix-blend-mode and
// opacity.
export function rainLook(bg, native, level = 1) {
  const light = bg ? 0.2126 * bg.r + 0.7152 * bg.g + 0.0722 * bg.b > 140 : false
  return {
    blend: native ? "normal" : light ? "multiply" : "screen",
    opacity: (native ? NATIVE_STRENGTH : STRENGTH) * level,
  }
}

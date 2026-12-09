// Golden coverage for crates/gpu/src/boxdraw.rs, from the page painter's own
// ui/view/boxdraw.js: every codepoint it may draw, at a few cell sizes, each
// rasterized with a recording ctx into a bitmap with an M-pixel margin.
// Regenerate: bun crates/gpu/testdata/boxdraw_golden.mjs > crates/gpu/testdata/boxdraw_golden.txt
// One line per (w, h, cp): "w h cp -" when it is left to the font, else
// "w h cp inked fnv1a64-of-the-0/1-bitmap".
import { drawCellGlyph } from "../../../ui/view/boxdraw.js"

const M = 8
const SIZES = [[7, 15], [8, 16], [9, 19], [10, 21], [16, 32]]
const CPS = []
for (let cp = 0x2500; cp <= 0x259f; cp++) CPS.push(cp)
CPS.push(0xe0b0, 0xe0b2, 0x25b6, 0x25b8, 0x25ba, 0x25c0, 0x25c2, 0x25c4)

for (const [w, h] of SIZES) {
  const W = w + 2 * M, H = h + 2 * M
  for (const cp of CPS) {
    const bm = new Uint8Array(W * H)
    const ctx = {
      fillRect(x, y, rw, rh) {
        for (let py = Math.max(0, y); py < Math.min(H, y + rh); py++)
          for (let px = Math.max(0, x); px < Math.min(W, x + rw); px++) bm[py * W + px] = 1
      },
    }
    if (!drawCellGlyph(ctx, cp, M, M, w, h)) {
      console.log(`${w} ${h} ${cp.toString(16)} -`)
      continue
    }
    let hash = 0xcbf29ce484222325n
    let n = 0
    for (const b of bm) {
      n += b
      hash ^= BigInt(b)
      hash = (hash * 0x100000001b3n) & 0xffffffffffffffffn
    }
    console.log(`${w} ${h} ${cp.toString(16)} ${n} ${hash.toString(16)}`)
  }
}

// node --test ui/view/test
import { test } from "node:test"
import assert from "node:assert/strict"
import { gpuSyncer, layoutKey } from "../gpu_sync.js"

function rig() {
  const state = { style: { px: 14 }, panes: [{ id: 1, fill: [0, 0, 10, 10], cells: [6, 4] }], ih: 600, dpr: 2 }
  const sends = []
  const frames = []
  const s = gpuSyncer(
    { style: () => state.style, panes: () => state.panes, innerHeight: () => state.ih, dpr: () => state.dpr },
    { style: (st) => sends.push(["style", st]), layout: (p, ih) => sends.push(["layout", p, ih]) },
    (f) => { frames.push(f); return frames.length },
    () => {},
  )
  const tick = () => { const f = frames.splice(0); for (const fn of f) fn() }
  return { state, sends, frames, s, tick }
}

test("nothing is read or sent until something schedules a sync", () => {
  const r = rig()
  assert.equal(r.frames.length, 0)
  r.s.schedule()
  r.s.schedule()
  r.s.schedule()
  assert.equal(r.frames.length, 1, "one frame however often it is asked")
  r.tick()
  assert.deepEqual(r.sends.map((x) => x[0]), ["style", "layout"])
})

test("only what changed is sent", () => {
  const r = rig()
  r.s.schedule(); r.tick()
  r.sends.length = 0
  r.s.schedule(); r.tick()
  assert.deepEqual(r.sends, [], "no change, no send")
  r.state.panes = [{ id: 1, fill: [0, 0, 20, 10], cells: [6, 4] }]
  r.s.schedule(); r.tick()
  assert.deepEqual(r.sends.map((x) => x[0]), ["layout"])
  r.state.style = { px: 16 }
  r.s.schedule(); r.tick()
  assert.deepEqual(r.sends.map((x) => x[0]), ["layout", "style"])
})

test("a pixel-ratio change alone resends the layout", () => {
  const r = rig()
  r.s.schedule(); r.tick()
  r.sends.length = 0
  r.state.dpr = 1
  r.s.schedule(); r.tick()
  assert.deepEqual(r.sends.map((x) => x[0]), ["layout"])
  assert.notEqual(layoutKey([], 600, 1), layoutKey([], 600, 2))
})

test("now() syncs at once; stop() ends it", () => {
  const r = rig()
  r.s.now()
  assert.equal(r.sends.length, 2)
  r.s.stop()
  r.state.dpr = 3
  r.s.schedule()
  r.s.now()
  r.tick()
  assert.equal(r.sends.length, 2)
})

// node --test ui/view/test
import { test } from "node:test"
import assert from "node:assert/strict"
import { paintSwitch } from "../paint_switch.js"

function rig() {
  const stops = []
  const sw = paintSwitch((paint) => stops.push(paint))
  return { sw, stops }
}

test("turned off while the painter is still starting: stopped once it has started", () => {
  const { sw, stops } = rig()
  sw.config({ paint: "native" })
  sw.config({ paint: "page" }) // Settings, another window or a hand edit, mid-start
  assert.deepEqual(stops, [], "nothing to stop before Rust holds the painter")
  sw.started()
  assert.deepEqual(stops, ["page"], "the saved value goes with the stop")
})

test("turned off and back on while starting: the painter stays", () => {
  const { sw, stops } = rig()
  sw.config({ paint: "page" })
  sw.config({ paint: "native" })
  sw.started()
  assert.deepEqual(stops, [])
})

test("a start that failed is never stopped", () => {
  const { sw, stops } = rig()
  sw.config({ paint: "page" })
  // startGpu answered false: started() is never called.
  sw.config({ paint: "page" })
  assert.deepEqual(stops, [])
})

test("turned off while it runs: stopped at once; after it ended, not again", () => {
  const { sw, stops } = rig()
  sw.started()
  sw.config({ paint: "native" })
  assert.deepEqual(stops, [])
  sw.config({ paint: "page" })
  assert.deepEqual(stops, ["page"])
  sw.ended() // gpu-failed with off: the page paints
  sw.config({ paint: "page" })
  assert.deepEqual(stops, ["page"])
})

test("unreadable settings (null) leave the last known value", () => {
  const { sw, stops } = rig()
  sw.config({ paint: "page" })
  sw.config(null) // config_get failed at boot
  sw.started()
  assert.deepEqual(stops, ["page"])
})

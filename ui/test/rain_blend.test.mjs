// node --test ui/test
import { test } from "node:test"
import assert from "node:assert/strict"
import { rainLook, STRENGTH, NATIVE_STRENGTH } from "../rain_blend.js"

const dark = { r: 18, g: 18, b: 20 }
const light = { r: 250, g: 250, b: 248 }

test("page painter: rain blends with the panes, screen on dark, multiply on light", () => {
  assert.deepEqual(rainLook(dark, false), { blend: "screen", opacity: STRENGTH })
  assert.deepEqual(rainLook(light, false), { blend: "multiply", opacity: STRENGTH })
  assert.equal(rainLook(null, false).blend, "screen")
})

test("native painter: nothing in the page to blend with, so plain and fainter", () => {
  for (const bg of [dark, light, null]) {
    const look = rainLook(bg, true)
    assert.equal(look.blend, "normal")
    assert.equal(look.opacity, NATIVE_STRENGTH)
  }
  assert.ok(NATIVE_STRENGTH < STRENGTH)
})

test("Go's shell_matrix_opacity scales either way", () => {
  assert.equal(rainLook(dark, false, 0.5).opacity, STRENGTH * 0.5)
  assert.equal(rainLook(dark, true, 0).opacity, 0)
})

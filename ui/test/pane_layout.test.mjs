import { test } from "node:test"
import assert from "node:assert/strict"
import { buildPaneLayout } from "../pane_layout.js"
import { removePane } from "../view/layout_ops.js"
import { page } from "../view/test/stub.mjs"

test("closing either side of a resized split lets the survivor fill the tab", () => {
  for (const dir of ["h", "v"]) {
    for (const side of ["a", "b"]) {
      const { doc, el } = page()
      const leaf = () => ({ pane: { el: doc.createElement("div") } })
      const tab = { el, tree: { dir, a: leaf(), b: leaf(), ratio: 0.75 } }
      const keep = tab.tree[side].pane
      buildPaneLayout(tab)
      assert.equal(keep.el.style.flex, side === "a" ? "0.75 1 0" : "0.25 1 0")
      tab.tree = removePane(tab.tree, tab.tree[side === "a" ? "b" : "a"].pane)
      assert.equal(buildPaneLayout(tab), keep.el)
      assert.equal(keep.el.style.flex, "")
      assert.equal(tab.tree.ratio, undefined)
    }
  }
})

test("maximizing a pane clears its weight only until unzoom", () => {
  const { doc, el } = page()
  const a = { pane: { el: doc.createElement("div") } }
  const b = { pane: { el: doc.createElement("div") } }
  const tab = { el, tree: { dir: "h", a, b, ratio: 0.75 } }
  buildPaneLayout(tab)
  tab.zoomed = b.pane
  assert.equal(buildPaneLayout(tab).style.flex, "")
  tab.zoomed = null
  buildPaneLayout(tab)
  assert.equal(b.pane.el.style.flex, "0.25 1 0")
})

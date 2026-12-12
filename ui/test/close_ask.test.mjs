import { test } from "node:test"
import assert from "node:assert/strict"
import { closeAsk, listed } from "../close_ask.js"

test("a tab of idle prompts closes without asking", () => {
  assert.equal(closeAsk([], false), null)
})

test("a tab with programs running asks and names them", () => {
  const one = closeAsk(["claude in suzuri"], false)
  assert.equal(one.title, "Close this tab?")
  assert.equal(one.yes, "Close tab")
  assert.equal(one.body, "Still running: claude in suzuri. Closing the tab ends it.")
  assert.equal(closeAsk(["claude in a", "node in b"], false).body, "Still running: claude in a and node in b. Closing the tab ends them.")
})

test("the last tab always asks to quit, naming what is running", () => {
  assert.equal(closeAsk([], true).body, "This is the last tab. Close the window?")
  const a = closeAsk(["vim in ~"], true)
  assert.equal(a.title, "Quit suzuri?")
  assert.equal(a.yes, "Quit")
  assert.equal(a.body, "Still running: vim in ~. Quitting ends it.")
})

test("a long list is cut, and says how many more", () => {
  assert.equal(listed(["a", "b", "c"]), "a, b and c")
  assert.equal(listed(["a", "b", "c", "d", "e"]), "a, b, c and 2 more")
})

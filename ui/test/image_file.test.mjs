// node --test ui/test
// Ctrl+click on an image file's path (ui/images.js): the image shows large,
// Escape in any pane closes it and is not the program's, and one that can't
// be shown says so.
import { test, beforeEach } from "node:test"
import assert from "node:assert/strict"
import { page, recordingHost, key, textarea } from "../view/test/stub.mjs"

const { mount } = await import("../view/index.js")
const { keyFilter } = await import("../pane_input.js")
const { shortcut } = await import("../shortcuts.js")
const { isImageFile, openImageFile, closeLarge } = await import("../images.js")

const URL_A = "file:///C:/my%20shots/dock%23wide.jpg"
let p, closed, decode
const modals = () => p.doc.body.children.filter((c) => c.className === "img-modal")
const caption = () => modals()[0].children[1].textContent

beforeEach(() => {
  p = page()
  p.win.innerWidth = 1000
  p.win.innerHeight = 800
  p.doc.querySelector = (sel) => (sel === ".img-modal" ? modals()[0] || null : null)
  globalThis.document = p.doc
  closed = 0
  decode = async () => ({ width: 2000, height: 1000, close() { closed++ } })
  globalThis.createImageBitmap = (blob) => decode(blob)
})

// Opens url; returns what it did besides showing an image.
async function open(url, invoke) {
  const did = []
  await openImageFile(url, { invoke, openLink: (failed) => did.push("openLink", failed), say: (line) => did.push(line), doc: p.doc })
  return did
}

test("only file links to images are for the large view", () => {
  for (const u of [URL_A, "file:///tmp/a.PNG", "FILE://localhost/tmp/a.webp"]) assert.equal(isImageFile(u), true, u)
  for (const u of ["https://x.y/a.png", "file:///tmp/a.txt", "file:///tmp/a.png.sh", "file:///tmp/a.png/"]) assert.equal(isImageFile(u), false, u)
})

test("the image shows large with its path; a click closes it", async () => {
  const calls = []
  let blob
  const decoded = decode
  decode = (b) => ((blob = b), decoded())
  const did = await open(URL_A, async (...a) => (calls.push(a), new Uint8Array([1, 2, 3]).buffer))
  assert.deepEqual(did, [])
  assert.deepEqual(calls, [["read_image_file", { url: URL_A }]])
  assert.equal(blob.size, 3)
  assert.equal(caption(), "C:\\my shots\\dock#wide.jpg")
  assert.deepEqual([modals()[0].children[0].width, modals()[0].children[0].height], [900, 450])
  assert.equal(closed, 1, "the bitmap is let go")
  modals()[0].dispatch("click")
  assert.equal(modals().length, 0)
  assert.equal(closeLarge(), false)
  await open("file:///tmp/a%20b.png", async () => new ArrayBuffer(1))
  assert.equal(caption(), "/tmp/a b.png")
})

test("Escape in any pane closes it and does not reach the program", async () => {
  const panes = [0, 1].map(() => {
    const host = recordingHost()
    const pane = { barActive: () => false, clearQueue() {} }
    host.keyFilter = keyFilter(pane, { isMac: false, shortcut, closeLarge, run() {}, now: () => 0 })
    const el = p.doc.createElement("div")
    p.doc.body.append(el)
    pane.view = mount(el, host)
    return { host, pane, el }
  })
  const esc = (x, repeat = false) => textarea(x.el).dispatch("keydown", key({ key: "Escape", code: "Escape", repeat }))
  for (const x of panes) {
    await open(URL_A, async () => new ArrayBuffer(1))
    assert.equal(modals().length, 1)
    assert.equal(esc(x).defaultPrevented, true)
    assert.equal(modals().length, 0)
    // Held down, it repeats: not the program's either.
    assert.equal(esc(x, true).defaultPrevented, true)
    assert.deepEqual(x.host.of("write"), [])
    // With none open it is the program's again.
    esc(x)
    assert.deepEqual(x.host.of("write"), [["\x1b"]])
  }
  for (const x of panes) x.pane.view.unmount()
})

test("one that can't be shown says why; others open as before", async () => {
  const fail = (err) => async () => { throw err }
  assert.deepEqual(await open(URL_A, fail({ line: "image not found" })), ["image not found"])
  assert.deepEqual(await open(URL_A, fail("ipc")), ["could not read the image"])
  assert.deepEqual(await open(URL_A, fail({ line: null })), ["openLink", "could not open the image"])
  decode = async () => { throw new Error("not an image") }
  assert.deepEqual(await open(URL_A, async () => new ArrayBuffer(1)), ["could not show the image"])
  assert.equal(modals().length, 0)
})

test("the last image asked for is the one that shows", async () => {
  let first
  const a = open(URL_A, () => new Promise((r) => { first = r }))
  await open("file:///tmp/b.png", async () => new ArrayBuffer(1))
  first(new ArrayBuffer(1))
  await a
  assert.equal(modals().length, 1)
  assert.equal(caption(), "/tmp/b.png")
  assert.equal(closed, 2)
  // One that fails late says nothing over it, and opens nothing.
  for (const err of [{ line: "image not found" }, { line: null }]) {
    let drop
    const late = open(URL_A, () => new Promise((_, r) => { drop = r }))
    await open("file:///tmp/b.png", async () => new ArrayBuffer(1))
    drop(err)
    assert.deepEqual(await late, [])
  }
})

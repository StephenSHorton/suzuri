// Native painting (rsz-gpu's host, NATIVE_PAINT.md): what the page tells
// the native painter, sent only when it changes and only when something
// could have changed it. No polling: the host page calls schedule() from
// the events that move or restyle panes (resize observers, the html
// element's attributes, a pixel-ratio change, a render, a pane getting its
// id, a font refit, a style change), and the next animation frame reads
// the look and every pane's place once. No Tauri: `send` makes the calls
// (gpu_style, gpu_layout).

// The layout key: the panes' places, the page's height and its pixel
// ratio (a move to a screen with another backing scale must reach the
// painter even when no box changed).
export function layoutKey(panes, innerHeight, dpr) {
  return JSON.stringify([panes, innerHeight, dpr])
}

// read: { style() -> object, panes() -> [{id, fill, cells}], innerHeight(),
// dpr() }; send: { style(style), layout(panes, innerHeight) }; raf/cancel:
// the frame scheduler (requestAnimationFrame by default).
export function gpuSyncer(read, send, raf = (f) => requestAnimationFrame(f), cancel = (h) => cancelAnimationFrame(h)) {
  const sent = { style: "", layout: "" }
  let pending = 0
  let stopped = false
  function sync() {
    pending = 0
    if (stopped) return
    const style = read.style()
    const s = JSON.stringify(style)
    if (s !== sent.style) {
      sent.style = s
      send.style(style)
    }
    const panes = read.panes()
    const ih = read.innerHeight()
    const l = layoutKey(panes, ih, read.dpr())
    if (l !== sent.layout) {
      sent.layout = l
      send.layout(panes, ih)
    }
  }
  return {
    // Sync on the next animation frame (once, however often it is asked).
    schedule() {
      if (pending || stopped) return
      pending = raf(sync) || -1
    },
    // Sync now (the window just became visible: frames may not run yet).
    now() {
      if (pending > 0) cancel(pending)
      sync()
    },
    // The painter is gone: nothing more is sent.
    stop() {
      stopped = true
      if (pending > 0) cancel(pending)
      pending = 0
    },
  }
}

// suzuri's side of the inline images: each pane's view (ui/view/images.js)
// has its own large-image modal, one on the page at a time. Escape closes
// it whichever pane opened it (pane_input.js keyFilter), as when suzuri had
// one textarea for every pane.
import { openLargeImage } from "./view/images.js"

// A link to an image file: a path printed in a pane, or an OSC 8 file link.
export const isImageFile = (url) => /^file:\/\/[^?#]+\.(png|jpe?g|gif|webp)$/i.test(url)

// The path in a file:// URL, for the caption.
function pathOf(url) {
  try {
    const p = decodeURIComponent(url.replace(/^file:\/\/(localhost)?/i, ""))
    return /^\/[a-z]:/i.test(p) ? p.slice(1).replace(/\//g, "\\") : p
  } catch {
    return url
  }
}

// Show an image file large. Only the last one asked for shows. When it can't
// be shown, say(line) tells why; a link the core does not read as an image on
// this computer's disks, or too large a one, goes to openLink(failed), as any
// other file link does; failed is the line to say when that fails too.
let asked = 0
export async function openImageFile(url, { invoke, openLink, say, doc = document }) {
  const n = ++asked
  let data
  try {
    data = await invoke("read_image_file", { url })
  } catch (err) {
    if (n !== asked) return
    if (err?.line === null) openLink("could not open the image")
    else say(err?.line || "could not read the image")
    return
  }
  let bitmap
  try {
    bitmap = await createImageBitmap(new Blob([new Uint8Array(data)]))
  } catch {
    if (n === asked) say("could not show the image")
    return
  }
  if (n === asked) openLargeImage({ bitmap, path: pathOf(url) }, doc)
  bitmap.close?.()
}

export function closeLarge() {
  const m = document.querySelector(".img-modal")
  if (!m) return false
  m.remove()
  return true
}

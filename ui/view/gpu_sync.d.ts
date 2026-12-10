// suzuri-view/gpu_sync.js: what the page tells the native painter (rsz-gpu's
// host, NATIVE_PAINT.md), on the next animation frame and only when it changed.

/** The look gpu_style takes: RGBA colours (0-255), the font size and the
 *  measured cell in CSS pixels, the baseline, devicePixelRatio, and the face
 *  (`bundled`: the bundled Gohu, whatever `face` says). */
export interface GpuStyle {
  void: number[]
  page: number[]
  selection: number[]
  cursorFill: number[]
  cursor: number[]
  px: number
  cw: number
  ch: number
  base: number
  dpr: number
  face?: string
  bundled?: boolean
}

/** One shown pane's place for gpu_layout, in CSS pixels from the page's top
 *  left: the body to fill and clip to (x, y, w, h), the top left of cell
 *  (0, 0), the rounded border box, its radius and border width, and whether
 *  it has the focus. Only the panes listed are painted natively. */
export interface GpuPlace {
  id: number
  fill: number[]
  cells: number[]
  frame?: number[]
  radius?: number
  border?: number
  focused?: boolean
}

export interface GpuSyncRead {
  style(): GpuStyle
  panes(): GpuPlace[]
  innerHeight(): number
  dpr(): number
}

export interface GpuSyncSend {
  /** invoke("gpu_style", { style }) */
  style(style: GpuStyle): void
  /** invoke("gpu_layout", { panes, innerHeight }) */
  layout(panes: GpuPlace[], innerHeight: number): void
}

export interface GpuSyncer {
  /** Sync on the next animation frame (once, however often it is asked). */
  schedule(): void
  /** Sync now (the window just became visible: frames may not run yet). */
  now(): void
  /** The painter is gone: nothing more is sent. */
  stop(): void
}

/** The key a layout is compared by: the places, the page's height and its pixel ratio. */
export function layoutKey(panes: GpuPlace[], innerHeight: number, dpr: number): string

export function gpuSyncer(
  read: GpuSyncRead,
  send: GpuSyncSend,
  raf?: (f: () => void) => number,
  cancel?: (h: number) => void,
): GpuSyncer

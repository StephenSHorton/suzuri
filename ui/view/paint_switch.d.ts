// suzuri-view/paint_switch.js: the Native painting setting as one window's
// page sees it (NATIVE_PAINT.md).

export interface PaintSwitch {
  /** Every settings change (a save here, another window, a hand edit). */
  config(cfg: { paint?: string } | null | undefined): void
  /** The painter runs (gpu_start answered). */
  started(): void
  /** The page paints again (failed, or turned off). */
  ended(): void
}

/** `stop(paint)` is called with the saved value ("page") when this window's
 *  painter should step aside: invoke("gpu_stop", { paint }). */
export function paintSwitch(stop: (paint: string) => void): PaintSwitch

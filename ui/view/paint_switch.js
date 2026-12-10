// The Native painting setting (`paint`, Settings › Look), as one window's
// page sees it: when the settings say "page" while this window's native
// painter runs, it is asked to step aside (the host calls gpu_stop with the
// saved value; NATIVE_PAINT.md). Settings that
// come while the painter is still starting are kept and checked once it has
// started: Rust can only stop a painter it already holds, and the page is
// not in gpu mode until then.
//
//   const sw = paintSwitch((paint) => invoke("gpu_stop", { paint }))
//   sw.config(cfg)   every settings change (a save here, another window, a hand edit)
//   sw.started()     the painter runs (startGpu answered true)
//   sw.ended()       the page paints again (failed, or turned off)

export function paintSwitch(stop) {
  let on = false
  let latest = null
  const check = () => {
    if (on && latest?.paint === "page") stop(latest.paint)
  }
  return {
    config(cfg) {
      if (!cfg) return
      latest = cfg
      check()
    },
    started() {
      on = true
      check()
    },
    ended() {
      on = false
    },
  }
}

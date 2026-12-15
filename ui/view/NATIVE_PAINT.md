# Native painting in another Tauri app

Suzuri paints its terminal panes natively by default. A native view sits
under a see-through webview and draws every pane's cells and cursor with wgpu
(Metal on macOS, Direct3D 12 on Windows). The page stays on top and keeps
doing everything else: keys, IME, the mouse, selection, images and menus. Any
Tauri 2 app can host the same painter. It needs two parts:

- **Rust:** the crate `rsz-gpu` with its `tauri` feature. Its module
  `rsz_gpu::host` is the host half Suzuri itself registers: the `gpu_*`
  commands, each window's painter, frame routing, and handing painting back
  to the page.
- **Page:** this package. `suzuri-view/gpu_sync.js` tells the painter the
  look and where each pane is. `suzuri-view/paint_switch.js` steps the
  painter aside when the setting turns it off. Each view runs in
  `paint: "external"` mode.

Suzuri's own wiring is the full worked example: `app/src/gpu.rs` and
`app/src/main.rs` (`gpu_hook`, `pane_sink`) for Rust, and `startGpu`,
`stopGpu`, `gpuStyle` and `gpuPanes` in `ui/app.js` for the page.

## Versions

| Part | Where | Notes |
|---|---|---|
| `rsz-gpu` | `{ git = "https://github.com/StephenSHorton/suzuri", tag = "gpu-v0.2.4", features = ["tauri"] }` | `host::closed` (step 6 below) needs `gpu-v0.2.1` or later; the watch for a painter that shows nothing needs `gpu-v0.2.2`, and noticing solid black over the terminals (Windows) needs `gpu-v0.2.3`, and a close that also cancels a painter still starting needs `gpu-v0.2.4`. The default feature, `native`, is the painter itself; it builds only for macOS and Windows targets. Elsewhere, or with `default-features = false`, the commands do nothing and `gpu_start` answers an error. |
| `rsz-term` | `term-v0.10.0` or later; the app's own pin can stay | rsz-gpu does not depend on rsz-term. It decodes rsz-term's frames, format version 1, and `term-v0.10.0`'s frames decode (a test in `grid.rs`). Later rsz-term adds an optional cluster table, which the painter draws whole. |
| `suzuri-view` | `https://github.com/StephenSHorton/suzuri/releases/download/view-v0.4.0/suzuri-view-0.4.0.tgz`, cut from the same commit as the tag | `gpu_sync.js` and `paint_switch.js` first shipped in 0.4.0. |

rsz-gpu builds against Tauri 2.12 (`webview2-com` 0.39 and `windows` 0.62 on
Windows, the versions wry 0.57 uses). A host must resolve the same Tauri,
wry and webview2-com. On Windows, `PlatformWebview::controller()` has to be
the very same `ICoreWebView2Controller` type the crate was built against.

## Rust: what the host app does

```rust
use rsz_gpu::host::{self, Painters, Policy, PanePaint, Routed};

tauri::Builder::default()
    // 1. One Painters, made with the app's own policy. Nothing in rsz-gpu
    //    reads a settings file.
    .manage(Painters::new(Policy {
        start: Box::new(|| if my_setting_is_native() { Ok(()) } else { Err("off".into()) }),
        steps_aside: Box::new(|paint| paint != "native"), // the value the page saved
    }))
    // 2. The page's commands, by these paths (cross-crate commands work in
    //    generate_handler!).
    .invoke_handler(tauri::generate_handler![
        host::gpu_start, host::gpu_stop, host::gpu_style, host::gpu_layout,
        host::gpu_visible, host::gpu_painted_seen, host::gpu_released,
        /* ...the app's own commands */
    ])
```

`Policy::default()` lets every window start a painter, and any value other
than `"native"` (or `"gpu"`, native painting forced by hand) turns it off.

**A painter that shows nothing** (since rsz-gpu 0.2.2). It hands painting
back to the page by itself, as for any failure, and logs
`paint: page (fallback: <reason>) in <label>`:

- its start has not answered in 20 s, or failed;
- the window can be seen and a pane is placed, but no frame has reached the
  screen in 12 s;
- on Windows only, three looks at the window find it bare where the painter
  drew, or (since 0.2.3) solid black over it, as an opaque canvas of the
  page's own would be. Something else there (a dialog over the page, another
  web view) does not count. The looks end once one finds the painter's text,
  so a cover that comes later is not noticed. macOS would need the screen
  recording permission for that, so there only the first two are watched.

`Painters::new(policy).with_checks(|| !forced_by_hand())` turns this off for
a window whose user forced native painting. Suzuri does so for
`"paint": "gpu"` in the settings file and for `RSZ_PAINT=gpu`. The log also
names the graphics chip and the time to the first frame.

**Order.** A layout may name a pane before `Painters::pane` adds it (a page
that knows its panes' ids before they attach), and a pane may be added again
under the same id: either takes its place from the last layout. Before 0.2.2
such a pane was never drawn, with no error, because the page sends a layout
only when it changes (horton#1927).

3. **When a pane opens** in webview `label`, before its shell can send a
   frame:

   ```rust
   let paint: Option<PanePaint> = painters.pane(label, id, &channel, Arc::new(move |seq| ack(id, seq)));
   ```

   - `channel` is the pane's `Channel<InvokeResponseBody>`. The painter sends
     `{"t":"painted", id, seq, cols, rows, cx, cy, shape, modes, offset,
     history}` there once a frame is on screen.
   - `ack` tells the pane that frames up to `seq` are painted. It can run
     before `pane_open` has answered, so hold an ack for a pane that is still
     opening, as Suzuri's `Panes::ack_or_hold` does.
   - `None` means the window has no painter: send frames to the page as
     usual.
4. **For each frame** from the pane, try the painter first:

   ```rust
   match paint.frame(&bytes) {
       Routed::Painter => {}                          // the painter took it, and acks it itself
       Routed::Refused(_) => pane.redraw(),           // it did not decode: ask for a full frame
       Routed::Page => send_to_page(bytes),           // the painter failed earlier: the page paints
   }
   ```
5. **When a pane ends**, call `paint.remove(&painters)`. When a pane closes
   without a hook in hand, call `painters.forget_pane(id)`.
6. **When a webview closes** that is not a window of its own (a child
   webview in a window that stays open, such as a drawer), call
   `host::closed(&app, label)`. Its painter comes out with no `gpu-failed`
   and no warning, and a webview opened again under the same label starts
   a painter of its own. A window's painter closes by itself when the
   window is destroyed. Panes that outlive the webview still hold their
   hook: `paint.remove` or `forget_pane` them, and call `Painters::pane`
   again for a webview opened anew. (Since rsz-gpu 0.2.1.)
   Since 0.2.4 it cancels a painter that is still starting too (its
   `gpu_start` answers an error). Off the main thread, call it once more
   after the webview's own `close()`: a `gpu_start` on its way can begin
   between the two, and one that begins after both finds no webview.

The bundled font: `gpu_start` takes `font`, the path of the Gohu `.ttf` among
the app's own assets (`app.asset_resolver()`). Import
`suzuri-view/fonts/GohuFontuni14NerdFontMono-Regular.ttf?url` (Vite), or
serve it yourself, and pass `new URL(url, location.href).pathname`.

The crate makes the webview see-through itself and puts it back on
hand-back. On macOS it sets the WKWebView's `drawsBackground` through
key-value coding; on Windows it sets the WebView2's default background
colour. It puts its own view under the webview in the same window. No Tauri
window option is needed for this: Suzuri's windows are not `transparent`,
and its `macOSPrivateApi: true` predates the painter.

## Page: what the host page does

1. **Start, before opening any pane:**
   - Listen for the `gpu-failed` event first. Its payload is
     `{ label, reason, off }`; ignore any whose `label` is another webview's.
   - Then `await invoke("gpu_start", { font })`. If it throws, there is no
     painter (the setting is off, the system has none, or it failed as it
     started). Paint as usual.
   - If `gpu-failed` came while `gpu_start` was still running, treat it as a
     failed start: call `gpu_released` and paint as usual.
2. **Mount each natively painted pane's view with `paint: "external"`.**
   - The view then only measures cells and places its unseen cursor for the
     IME.
   - Frames never reach the page. On each `painted` message on the pane's
     Channel, call `view.painted(msg)` (the cursor, badges, scroll state),
     then `invoke("gpu_painted_seen", { id: msg.id })` so the next header
     can come.
   - `view.painted` calls the host's `ack` as usual. While the painter runs,
     that `ack` must do nothing, because the painter has acked the frame to
     the pane already. Suzuri's `ackFrame` returns early in gpu mode.
   - Drop a `painted` message that arrives once the page paints again.
3. **Keep the painter told** with `gpuSyncer`, from `suzuri-view/gpu_sync.js`:

   ```js
   const sync = gpuSyncer(
     { style: readStyle, panes: readPlaces, innerHeight: () => innerHeight, dpr: () => devicePixelRatio || 1 },
     { style: (style) => invoke("gpu_style", { style }), layout: (panes, innerHeight) => invoke("gpu_layout", { panes, innerHeight }) },
   )
   ```

   - **`readStyle()`** returns `GpuStyle`:
     - `void`: the terminal background.
     - `page`: the page's own background under everything it leaves clear.
     - `selection`, `cursorFill` and `cursor`.
     - These colours are RGBA arrays (0-255). Suzuri resolves CSS colours
       through a 1×1 canvas.
     - `px`, and the view's `cellMetrics()` `cw`, `ch` and `base`.
     - `dpr`.
     - `face` (the chosen family) and `bundled` (true for Gohu).
   - **`readPlaces()`** returns one `GpuPlace` per shown, natively painted
     pane, in CSS pixels from the page's top left:
     - `fill`: the pane body (x, y, w, h).
     - `cells`: the top left of the view's canvas.
     - `frame`, `radius` and `border`: the pane's rounded border box.
     - `focused`.

     **Only listed panes are drawn.** A hidden tab, or a pane the page paints
     itself (Hearth's remote panes), is simply left out.
   - **Call `sync.schedule()`** on anything that can move or restyle a pane:
     - a ResizeObserver on the root and each pane body (`sync.now()` there,
       so a sash drag lands this frame);
     - window `resize`;
     - attribute changes on `<html>` (theme);
     - the view's style or font changes;
     - a `matchMedia("(resolution: …dppx)")` change;
     - a pane getting its id;
     - focus moving.
   - **On `visibilitychange`**, call `invoke("gpu_visible", { on: !document.hidden })`,
     then `sync.now()` when visible.
4. **Make the natively painted areas see-through.**
   - Suzuri adds `html.gpu` and sets `html.gpu, html.gpu body, html.gpu .pane { background: transparent }`
     and `html.gpu .pane .cursor { visibility: hidden }`. The painter draws
     the page colour, the panes and the cursor.
   - A host that mixes painters in one window should clear only the natively
     painted panes, and its own background behind them. A page-painted pane
     keeps its background.
5. **The setting:**
   - Make `const sw = paintSwitch((paint) => invoke("gpu_stop", { paint }))`
     from `suzuri-view/paint_switch.js`.
   - Call `sw.config(cfg)` on every settings change, `sw.started()` once
     `gpu_start` answered, and `sw.ended()` when the page paints again.
   - `gpu_stop` asks the `Policy`. When the painter steps aside, the page
     gets `gpu-failed` with `off: true`.
6. **Hand-back** (`gpu-failed` after a start, whether a failure or `off`):
   1. Stop the syncer and the observers, and remove `html.gpu`.
   2. Call `view.paintHere()` on every view.
   3. `await invoke("gpu_released")`. From then on frames come to the page.
   4. Ask every pane for a full frame (Suzuri: `pane_redraw`), including a
      pane that gets its id later.
   
   Turning the setting back on applies to new windows only.

## Checks

- `cargo build -p rsz-gpu --example host --features tauri` builds a minimal
  outside host: `crates/gpu/examples/host.rs`.
- `cargo test -p rsz-gpu --features tauri` runs the painter's tests and the
  host's (pacing, the policy, the shape of the page's messages).
  On Windows two of them (`cargo test -p rsz-gpu --lib win::`) read real
  off-screen windows back, so they need a signed-in, unlocked desktop and
  fail without one; `RSZ_GPU_NO_DESKTOP=1` skips them.
- `node --test ui/view/test/*.test.mjs` runs the page modules' tests, and
  `types.test.mjs` checks their `.d.ts`.

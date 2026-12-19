# suzuri-view changelog

Each section is one release, `view-v<version>`. `scripts/release/view.sh`
puts the section for the version being released into the release notes.

## Unreleased

New for hosts:
- **Image paths are links.** With an `rsz-term` from the same suzuri, `host.link` also answers for the absolute path of an image file in the text (png, jpg, jpeg, gif, webp), on every row the path is wrapped over, in full-screen programs too. The link's `url` is the file's `file:///` URL. Web links and OSC 8 links come first, as before. `Pane::link_at` now reads the disk for this: call it off the UI thread.
- **A wrapped web address is one link.** With an `rsz-term` from the same suzuri, `host.link` gives the whole address on each row it is wrapped over, whether the terminal or a program such as Claude Code broke it. Before, the first row opened a cut address and the others nothing.
- **`openLargeImage({ bitmap, path, name }, doc?)`.** The large view a click on an inline image opens, for a host that shows an image file from `openUrl` itself. `rsz_term::images::read_local_image` reads the file and refuses network paths.

## 0.4.0

Changes since 0.3.1 (view-v0.3.1, 2026-11-24).

New for hosts:
- **Native painting from another Tauri app.** `suzuri-view/gpu_sync.js` (`gpuSyncer`, `layoutKey`) and `suzuri-view/paint_switch.js` (`paintSwitch`) now ship in the package, with types. They are the page side of the native GPU painter, `rsz-gpu`, whose `tauri` feature is the Rust side. `NATIVE_PAINT.md` lists everything the host app must call.
- **`view.paintHere(makeScreen?)`.** A host painting a view's frames itself (`paint: "external"`) can now hand painting back to the view. The view then paints its own frames, and the host feeds it a full frame.
- **Settings window: Native painting** (part `paint`, key `paint`: `"native"` or `"page"`). Look shows the switch only when `meta.native_paint` is true. Cancel never puts it back (`KEPT_ON_CANCEL`, which also keeps `window`).
- **Settings window: Rain** (part `rain`, key `shell_ambient`: `"rain"` or `"none"`), on Look. The package only shows the switch; drawing the rain is the host's job. `ALL_PARTS` now includes `rain` and `paint`. A host that passes `ALL_PARTS` and draws no rain should leave `rain` out. `TERMINAL_PARTS` is unchanged.

Drawing (the page painter now matches the native one):
- **Box drawing across both cells of a wide character.** A box-drawing or block glyph in a wide cell now fills both cells, as the native painter draws it.
- **Block elements.** Quadrants (▖▗▘▙▚▛▜▝▞▟), the lower eighths (▂▃▅▆▇), the left eighths (▉▊▋) and ▕ are drawn as themselves. Before, they filled the whole cell.

Nothing was removed and no exports were renamed. The frame format is still version 1.

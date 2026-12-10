fn main() {
    // The webview is built by Vite into ui/dist (`npm run build` in ui/,
    // which `cargo tauri build` runs first). A plain `cargo build` embeds
    // whatever is there, so refuse to build without it rather than ship an
    // empty window.
    let dist = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../ui/dist/index.html");
    println!("cargo:rerun-if-changed=../ui/dist/index.html");
    if !dist.exists() {
        panic!(
            "ui/dist is missing: run `npm ci && npm run build` in ui/ first (cargo tauri build does it for you)"
        );
    }
    // The native painter (gpu.rs): the gpu-paint feature (default) on a
    // macOS or Windows target. The feature is on everywhere, but rsz-gpu is
    // a macOS and Windows dependency, so the code checks this cfg instead.
    println!("cargo:rustc-check-cfg=cfg(gpu_paint)");
    let feature = std::env::var_os("CARGO_FEATURE_GPU_PAINT").is_some();
    let painter = std::env::var("CARGO_CFG_TARGET_OS")
        .is_ok_and(|os| os == "macos" || os == "windows");
    if feature && painter {
        println!("cargo:rustc-cfg=gpu_paint");
    }
    tauri_build::build();
}

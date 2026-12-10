fn main() {
    // `painter`: a system the painter draws on (macOS through Metal,
    // Windows through Direct3D 12), with the `native` feature (default).
    // Elsewhere, or without it, only the frame decoder builds, and
    // Gpu::attach says there is no painter.
    println!("cargo:rustc-check-cfg=cfg(painter)");
    let os = std::env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    let native = std::env::var_os("CARGO_FEATURE_NATIVE").is_some();
    if native && (os == "macos" || os == "windows") {
        println!("cargo:rustc-cfg=painter");
    }
}

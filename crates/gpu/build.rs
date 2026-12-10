fn main() {
    // `painter`: a system the painter draws on (macOS through Metal,
    // Windows through Direct3D 12). Elsewhere only the frame decoder builds,
    // and Gpu::attach says there is no painter.
    println!("cargo:rustc-check-cfg=cfg(painter)");
    let os = std::env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    if os == "macos" || os == "windows" {
        println!("cargo:rustc-cfg=painter");
    }
}

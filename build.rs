fn main() {
    // Windows MSVC defaults to a 1 MiB main-thread stack, which is smaller than
    // Linux/macOS (8 MiB) and can overflow in debug builds during CLI/workbench init.
    let target_os = std::env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    let target_env = std::env::var("CARGO_CFG_TARGET_ENV").unwrap_or_default();
    if target_os == "windows" && target_env == "msvc" {
        println!("cargo:rustc-link-arg=/STACK:8388608");
    }
}

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    // Lets the helper start on a PC without vulkan-1.dll, see disable_missing_vulkan
    let env = |name| std::env::var(name).unwrap_or_default();
    if env("CARGO_FEATURE_VULKAN") == "1" && env("CARGO_CFG_TARGET_ENV") == "msvc" {
        println!("cargo:rustc-link-arg=/DELAYLOAD:vulkan-1.dll");
        println!("cargo:rustc-link-arg=delayimp.lib");
    }
}

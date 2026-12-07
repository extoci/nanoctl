use std::env;
#[cfg(feature = "x264")]
use std::path::PathBuf;

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    #[cfg(feature = "x264")]
    build_x264();
    if env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("linux")
        && env::var_os("CARGO_FEATURE_MEDIA").is_some()
    {
        println!("cargo:rerun-if-changed=src/nvenc.c");
        println!("cargo:rustc-link-lib=dl");
        cc::Build::new()
            .file("src/nvenc.c")
            .std("c11")
            .compile("nanoctl_nvenc");
    }
    if env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows")
        && env::var_os("CARGO_FEATURE_MEDIA").is_some()
    {
        println!("cargo:rerun-if-changed=src/windows_nvenc.c");
        println!("cargo:rerun-if-changed=vendor/nvenc/nvEncodeAPI.h");
        cc::Build::new()
            .file("src/windows_nvenc.c")
            .include("vendor/nvenc")
            .compile("nanoctl_win_nvenc");
    }
}

#[cfg(feature = "x264")]
fn build_x264() {
    // libx264 is only dlopen'ed at runtime, so the build needs its headers alone. pkg-config
    // supplies them where it exists; NANOCTL_X264_INCLUDE covers platforms like Windows where
    // a vendored/libx264-dev tree is the only source of x264.h.
    let include_paths: Vec<PathBuf> = match env::var_os("NANOCTL_X264_INCLUDE") {
        Some(dir) if !dir.is_empty() => vec![PathBuf::from(dir)],
        _ => {
            pkg_config::Config::new()
                .cargo_metadata(false)
                .statik(false)
                .probe("x264")
                .expect(
                    "feature x264 requires system libx264 headers (libx264-dev) or \
                 NANOCTL_X264_INCLUDE=<dir containing x264.h>",
                )
                .include_paths
        }
    };
    let mut build = cc::Build::new();
    build.file("src/x264_shim.c");
    for include in include_paths {
        build.include(include);
    }
    build.compile("nanoctl_x264_shim");
    if env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("linux") {
        println!("cargo:rustc-link-lib=dl");
    }
    println!("cargo:rerun-if-changed=src/x264_shim.c");
}

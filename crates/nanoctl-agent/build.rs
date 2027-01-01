use std::env;
#[cfg(any(feature = "x264", feature = "svt-av1"))]
use std::path::PathBuf;

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rustc-check-cfg=cfg(app_embedded)");
    if env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        embed_app();
        embed_av2();
    }
    #[cfg(feature = "x264")]
    build_x264();
    #[cfg(feature = "svt-av1")]
    build_svt_av1();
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

/// `NANOCTL_APP` names the built window program. Without it this builds the command line only.
fn embed_app() {
    println!("cargo:rerun-if-env-changed=NANOCTL_APP");
    if let Some(app) = env::var_os("NANOCTL_APP").filter(|path| !path.is_empty()) {
        let app = std::fs::canonicalize(&app)
            .unwrap_or_else(|error| panic!("NANOCTL_APP {}: {error}", app.display()));
        println!("cargo:rerun-if-changed={}", app.display());
        println!("cargo:rustc-env=NANOCTL_APP={}", app.display());
        println!("cargo:rustc-cfg=app_embedded");
    }
    for file in ["windows.rc", "nanoctl.manifest"] {
        println!("cargo:rerun-if-changed={file}");
    }
    embed_resource::compile_for("windows.rc", ["nanoctl"], embed_resource::NONE)
        .manifest_optional()
        .unwrap();
}

/// `NANOCTL_AV2` names the folder that `labs/av2/build.sh` made. Without it there is no AV2 Lab.
fn embed_av2() {
    println!("cargo:rerun-if-env-changed=NANOCTL_AV2");
    let mut files = String::new();
    if let Some(folder) = env::var_os("NANOCTL_AV2").filter(|path| !path.is_empty()) {
        let folder = std::fs::canonicalize(&folder)
            .unwrap_or_else(|error| panic!("NANOCTL_AV2 {}: {error}", folder.display()));
        println!("cargo:rerun-if-changed={}", folder.display());
        for file in std::fs::read_dir(&folder).unwrap().flatten() {
            let name = file.file_name().into_string().unwrap();
            files += &format!("({name:?}, include_bytes!({:?})),", file.path());
        }
    }
    let list = std::path::Path::new(&env::var_os("OUT_DIR").unwrap()).join("av2_files.rs");
    std::fs::write(list, format!("&[{files}]")).unwrap();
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

#[cfg(feature = "svt-av1")]
fn build_svt_av1() {
    println!("cargo:rerun-if-env-changed=NANOCTL_SVT_AV1_INCLUDE");
    println!("cargo:rerun-if-env-changed=NANOCTL_SVT_AV1_STATIC");
    let archive = env::var_os("NANOCTL_SVT_AV1_STATIC").map(PathBuf::from);
    // pkg-config supplies them where it exists; NANOCTL_SVT_AV1_INCLUDE covers platforms
    // where a vendored tree is the only source of EbSvtAv1Enc.h.
    let include_paths: Vec<PathBuf> = match env::var_os("NANOCTL_SVT_AV1_INCLUDE") {
        Some(dir) if !dir.is_empty() => vec![PathBuf::from(dir)],
        _ => {
            pkg_config::Config::new()
                .cargo_metadata(false)
                .statik(false)
                .probe("SvtAv1Enc")
                .expect(
                    "feature svt-av1 requires system libSvtAv1Enc headers or \
                 NANOCTL_SVT_AV1_INCLUDE=<dir containing EbSvtAv1Enc.h>",
                )
                .include_paths
        }
    };
    let mut build = cc::Build::new();
    build.file("src/svt_av1_shim.c");
    if archive.is_some() {
        build.define("NANO_SVT_STATIC", None);
    }
    for include in include_paths {
        // svt-av1 headers live in an svt-av1/ subdirectory on most systems.
        build.include(include.join("svt-av1"));
        build.include(include);
    }
    build.compile("nanoctl_svt_av1_shim");
    if let Some(dir) = archive {
        println!("cargo:rustc-link-search=native={}", dir.display());
        println!("cargo:rustc-link-lib=static=SvtAv1Enc");
        println!("cargo:rerun-if-changed={}", dir.display());
    }
    if env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("linux") {
        println!("cargo:rustc-link-lib=dl");
    }
    println!("cargo:rerun-if-changed=src/svt_av1_shim.c");
}

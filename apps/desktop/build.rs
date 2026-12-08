fn main() {
    #[cfg(target_os = "macos")]
    {
        println!("cargo:rustc-link-lib=framework=VideoToolbox");
        println!("cargo:rustc-link-lib=framework=CoreMedia");
        println!("cargo:rustc-link-lib=framework=CoreVideo");
        println!("cargo:rustc-link-lib=framework=CoreFoundation");
    }
    #[cfg(target_os = "windows")]
    embed_resource::compile("assets/windows.rc", embed_resource::NONE)
        .manifest_optional()
        .unwrap();
}

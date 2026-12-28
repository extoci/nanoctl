fn main() {
    if cfg!(feature = "prealpha")
        && std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows")
    {
        println!("cargo:rerun-if-changed=windows.rc");
        println!("cargo:rerun-if-changed=../desktop/assets/icon.ico");
        embed_resource::compile("windows.rc", embed_resource::NONE)
            .manifest_optional()
            .unwrap();
    }
}

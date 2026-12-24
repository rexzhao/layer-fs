fn main() {
    println!("cargo:rustc-check-cfg=cfg(pack_mmap)");
    println!("cargo:rerun-if-changed=src/pack/mapped.c");
    if std::env::var("CARGO_CFG_TARGET_ENV").as_deref() == Ok("msvc")
        && std::env::var("CARGO_CFG_TARGET_POINTER_WIDTH").as_deref() == Ok("64")
    {
        println!("cargo:rustc-cfg=pack_mmap");
        cc::Build::new().file("src/pack/mapped.c").compile("mapped");
    }
}

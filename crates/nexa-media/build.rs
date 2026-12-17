fn main() {
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("linux") {
        println!("cargo:rerun-if-changed=src/linux/nvenc_shim.c");
        println!("cargo:rerun-if-changed=src/linux/ffnvcodec/nvEncodeAPI.h");
        println!("cargo:rerun-if-changed=src/linux/ffnvcodec/dynlink_cuda.h");
        cc::Build::new()
            .file("src/linux/nvenc_shim.c")
            .include("src/linux")
            .opt_level(2)
            .warnings(false)
            .compile("nexa_nvenc_shim");
        println!("cargo:rustc-link-lib=dl");
    }
}

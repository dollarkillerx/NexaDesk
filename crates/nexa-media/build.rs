fn main() {
    println!("cargo:rerun-if-env-changed=CARGO_FEATURE_LINUX_DESKTOP");
    let is_linux = std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("linux");
    let linux_desktop = std::env::var_os("CARGO_FEATURE_LINUX_DESKTOP").is_some();
    if is_linux && linux_desktop {
        let ffnvcodec = "../../third_party/ffnvcodec";
        let libva = "../../third_party/libva";
        println!("cargo:rerun-if-changed=src/linux/nvenc_shim.c");
        println!("cargo:rerun-if-changed=src/linux/vaapi_shim.c");
        println!("cargo:rerun-if-changed=src/linux/dmabuf_shim.c");
        println!("cargo:rerun-if-changed={ffnvcodec}/nvEncodeAPI.h");
        println!("cargo:rerun-if-changed={ffnvcodec}/dynlink_cuda.h");
        println!("cargo:rerun-if-changed={libva}/va/va.h");
        cc::Build::new()
            .file("src/linux/nvenc_shim.c")
            .include("src/linux")
            .include(ffnvcodec)
            .opt_level(2)
            .warnings(false)
            .compile("nexa_nvenc_shim");
        cc::Build::new()
            .file("src/linux/vaapi_shim.c")
            .include("src/linux")
            .include(libva)
            .opt_level(2)
            .warnings(false)
            .compile("nexa_vaapi_shim");
        cc::Build::new()
            .file("src/linux/dmabuf_shim.c")
            .include("src/linux")
            .include(ffnvcodec)
            .opt_level(2)
            .warnings(false)
            .compile("nexa_dmabuf_shim");
        println!("cargo:rustc-link-lib=dl");
    }
}

fn main() {
    println!("cargo:rerun-if-changed=native/raw_bridge.cpp");
    println!("cargo:rerun-if-changed=native/raw_bridge.h");
    println!("cargo:rerun-if-changed=native/libraw/libraw");
    println!("cargo:rerun-if-changed=native/jpeg_bridge.c");
    println!("cargo:rerun-if-changed=native/jpeg");
    println!("cargo:rerun-if-changed=chromora.rc");
    println!("cargo:rerun-if-changed=assets/branding/chromora-app-icon.ico");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        // GPUI loads icon resource 1 from the executable for the main window.
        embed_resource::compile_for("chromora.rc", &["chromora"], embed_resource::NONE)
            .manifest_required()
            .expect("failed to embed the Chromora Windows icon");
        cc::Build::new()
            .file("native/jpeg_bridge.c")
            .include("native/jpeg")
            .flag_if_supported("/utf-8")
            .compile("chromora_jpeg_bridge");
        println!("cargo:rustc-link-search=native={}/native/jpeg", std::env::var("CARGO_MANIFEST_DIR").unwrap());
        println!("cargo:rustc-link-lib=static=jpeg-static");
        cc::Build::new()
            .cpp(true)
            .file("native/raw_bridge.cpp")
            .include("native/libraw")
            .flag_if_supported("/std:c++17")
            .flag_if_supported("/utf-8")
            .compile("chromora_raw_bridge");
    }
}

fn main() {
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("macos") {
        let file = "src/desktop/macos/screenshot.m";
        println!("cargo:rerun-if-changed={file}");
        let panel = "src/overlay/macos/settings.m";
        println!("cargo:rerun-if-changed={panel}");
        println!("cargo:rustc-link-lib=framework=Security");
        cc::Build::new()
            .file(panel)
            .file(file)
            .flag("-fobjc-arc")
            .flag("-fblocks")
            .compile("deskdive_capture");
        println!("cargo:rustc-link-lib=framework=Foundation");
        println!("cargo:rustc-link-arg=-Wl,-weak_framework,ScreenCaptureKit");
    }
}

fn main() {
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("macos") {
        let file = "src/desktop/macos/screenshot.m";
        println!("cargo:rerun-if-changed={file}");
        let focus = "src/desktop/macos/focus.m";
        println!("cargo:rerun-if-changed={focus}");
        let placement = "src/overlay/macos/placement.m";
        println!("cargo:rerun-if-changed={placement}");
        let menu = "src/overlay/macos/menu.m";
        println!("cargo:rerun-if-changed={menu}");
        let panel = "src/overlay/macos/settings.m";
        println!("cargo:rerun-if-changed={panel}");
        println!("cargo:rustc-link-lib=framework=Security");
        println!("cargo:rustc-link-lib=framework=Vision");
        let ocr = "src/desktop/macos/ocr.m";
        println!("cargo:rerun-if-changed={ocr}");
        // cc otherwise targets the SDK version and Clang can fold away
        // @available(macOS 14, *), bypassing Quartz on older systems.
        const TARGET: &str = "MACOSX_DEPLOYMENT_TARGET";
        println!("cargo:rerun-if-env-changed={TARGET}");
        let mut build = cc::Build::new();
        if std::env::var_os(TARGET).is_none() {
            build.env(TARGET, "11.0");
        }
        build
            .file(focus)
            .file(ocr)
            .file(placement)
            .file(menu)
            .file(panel)
            .file(file)
            .flag("-fobjc-arc")
            .flag("-fblocks")
            .compile("deskdive_capture");
        println!("cargo:rustc-link-lib=framework=Foundation");
        println!("cargo:rustc-link-arg=-fapple-link-rtlib");
        println!("cargo:rustc-link-arg=-Wl,-weak_framework,ScreenCaptureKit");
    }
}

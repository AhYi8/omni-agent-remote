fn main() {
    #[cfg(target_os = "macos")]
    {
        println!("cargo:rerun-if-changed=src/macos_bridge.m");
        cc::Build::new()
            .file("src/macos_bridge.m")
            .flag("-fobjc-arc")
            .flag("-fmodules")
            .flag("-mmacosx-version-min=12.3")
            .compile("macos_bridge");

        for fw in [
            "Foundation",
            "AppKit",
            "CoreGraphics",
            "CoreFoundation",
            "CoreMedia",
            "CoreVideo",
            "QuartzCore",
            "VideoToolbox",
            "ScreenCaptureKit",
            "ApplicationServices",
        ] {
            println!("cargo:rustc-link-lib=framework={fw}");
        }
    }
}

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
            "IOKit",
        ] {
            println!("cargo:rustc-link-lib=framework={fw}");
        }

        // Link Apple's clang_rt.osx for ___isPlatformVersionAtLeast emitted by @available().
        if let Ok(out) = std::process::Command::new("clang")
            .arg("--print-resource-dir")
            .output()
        {
            if out.status.success() {
                let res_dir = String::from_utf8_lossy(&out.stdout).trim().to_string();
                let lib_dir = format!("{res_dir}/lib/darwin");
                if std::path::Path::new(&lib_dir)
                    .join("libclang_rt.osx.a")
                    .exists()
                {
                    println!("cargo:rustc-link-search=native={lib_dir}");
                    println!("cargo:rustc-link-lib=static=clang_rt.osx");
                }
            }
        }
    }
}

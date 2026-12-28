// Copyright (C) 2026 AnalyseDeCircuit
// SPDX-License-Identifier: GPL-3.0-only

fn main() {
    println!("cargo:rerun-if-changed=native");
    match std::env::var("CARGO_CFG_TARGET_OS").unwrap().as_str() {
        "macos" => {
            cc::Build::new()
                .file("native/apple.c")
                .compile("desktop_decode");
            cc::Build::new()
                .file("native/canvas.m")
                .flag("-fobjc-arc")
                .compile("desktop_metal");
            for framework in [
                "Metal",
                "Foundation",
                "VideoToolbox",
                "CoreMedia",
                "CoreVideo",
                "CoreFoundation",
                "IOKit",
            ] {
                println!("cargo:rustc-link-lib=framework={framework}");
            }
        }
        "windows" => {
            cc::Build::new()
                .cpp(true)
                .std("c++17")
                .file("native/windows.cpp")
                .compile("desktop_decode");
            for lib in [
                "d3d11",
                "dxgi",
                "dxguid",
                "mfuuid",
                "wmcodecdspuuid",
                "ole32",
            ] {
                println!("cargo:rustc-link-lib={lib}");
            }
        }
        "linux" => {
            cc::Build::new()
                .file("native/egl.c")
                .compile("desktop_dmabuf");
            println!("cargo:rustc-link-lib=dl");
        }
        _ => {}
    }
}

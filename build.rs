//! Build the macOS FairPlay helper (`scl-fairplay`) with swiftc.
//!
//! The helper is a small Swift executable that owns AVPlayer +
//! AVContentKeySession(.fairPlayStreaming). It is copied next to the Rust
//! binary so `scl` can spawn it from `current_exe().parent()`.

use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=native/fairplay/main.swift");

    if env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("macos") {
        return;
    }

    let manifest = PathBuf::from(env::var("CARGO_MANIFEST_DIR").expect("manifest dir"));
    let out_dir = PathBuf::from(env::var("OUT_DIR").expect("out dir"));
    let source = manifest.join("native/fairplay/main.swift");
    let helper = out_dir.join("scl-fairplay");
    let module_cache = out_dir.join("swift-module-cache");

    // `target/<profile>` is three levels above OUT_DIR
    // (target/<profile>/build/<pkg>-<hash>/out).
    let profile_dir = out_dir
        .ancestors()
        .nth(3)
        .map(Path::to_path_buf)
        .unwrap_or_else(|| out_dir.clone());
    let installed = profile_dir.join("scl-fairplay");

    println!(
        "cargo:rustc-env=SCL_FAIRPLAY_BUILD_PATH={}",
        helper.display()
    );

    if is_fresh(&source, &helper) {
        let _ = fs::copy(&helper, &installed);
        return;
    }

    if let Err(err) = fs::create_dir_all(&module_cache) {
        println!("cargo:warning=could not create swift module cache: {err}");
    }

    // Cross-compiling (e.g. an x86_64 release on an arm64 Mac) must produce
    // a helper for the *target* arch, not the host.
    let arch = env::var("CARGO_CFG_TARGET_ARCH").unwrap_or_else(|_| "arm64".into());
    let swift_arch = if arch == "x86_64" { "x86_64" } else { "arm64" };
    let swift_target = format!("{swift_arch}-apple-macosx14.0");

    let status = Command::new("swiftc")
        .args(["-O", "-swift-version", "5", "-target", &swift_target])
        .args(["-module-cache-path"])
        .arg(&module_cache)
        .args(["-framework", "AVFoundation", "-framework", "Foundation"])
        .arg(&source)
        .arg("-o")
        .arg(&helper)
        .status();

    match status {
        Ok(status) if status.success() => {
            if let Err(err) = fs::copy(&helper, &installed) {
                println!(
                    "cargo:warning=could not copy scl-fairplay to {}: {err}",
                    installed.display()
                );
            }
        }
        Ok(status) => {
            println!(
                "cargo:warning=swiftc failed ({status}); FairPlay playback will be unavailable"
            );
        }
        Err(err) => {
            println!(
                "cargo:warning=swiftc not available ({err}); FairPlay playback will be unavailable"
            );
        }
    }
}

fn is_fresh(source: &Path, output: &Path) -> bool {
    let (Ok(src), Ok(out)) = (fs::metadata(source), fs::metadata(output)) else {
        return false;
    };
    match (src.modified(), out.modified()) {
        (Ok(src), Ok(out)) => out >= src,
        _ => false,
    }
}

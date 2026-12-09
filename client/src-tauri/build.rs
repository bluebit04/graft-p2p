use std::path::PathBuf;
use std::process::Command;

fn main() {
    let manifest = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let repo = manifest
        .parent()
        .and_then(|p| p.parent())
        .expect("client/src-tauri sits two levels under the repo root");
    let libdir = repo.join(".deps/usr/lib64");
    let libvlc = libdir.join("libvlc.so");
    if !libvlc.exists() {
        panic!(
            "missing {} — run scripts/build-libvlc.sh",
            libvlc.display()
        );
    }

    let nm = Command::new("nm")
        .args(["-D", libvlc.to_str().unwrap_or("")])
        .output()
        .expect("nm -D on libvlc.so");
    let symbols = String::from_utf8_lossy(&nm.stdout);
    if !symbols.contains("libvlc_video_set_output_callbacks") {
        panic!(
            "{} does not export libvlc_video_set_output_callbacks",
            libvlc.display()
        );
    }

    println!("cargo:rustc-link-search=native={}", libdir.display());
    println!("cargo:rustc-link-lib=dylib=vlc");
    println!("cargo:rustc-link-lib=dylib=vlccore");
    println!("cargo:rustc-link-lib=dylib=fontconfig");
    // client/src-tauri/target/debug and the repo target/debug both have to find .deps.
    println!("cargo:rustc-link-arg=-Wl,-rpath,$ORIGIN/../../../../.deps/usr/lib64");
    println!("cargo:rustc-link-arg=-Wl,-rpath,$ORIGIN/../../.deps/usr/lib64");

    let inc = repo.join(".deps/usr/include");
    if inc.join("vlc/libvlc.h").exists() {
        println!("cargo:include={}", inc.display());
    }

    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed={}", libvlc.display());
}

fn main() {
    let manifest = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let deps_lib = manifest
        .join("../../.deps/usr/lib64")
        .canonicalize()
        .unwrap_or_else(|_| manifest.join("../../.deps/usr/lib64"));
    let deps_inc = manifest
        .join("../../.deps/usr/include")
        .canonicalize()
        .unwrap_or_else(|_| manifest.join("../../.deps/usr/include"));

    // Prefer extracted devel stubs + system sonames (no root for vlc-devel install).
    if deps_lib.join("libvlc.so").exists()
        || std::path::Path::new("/usr/lib64/libvlc.so.5").exists()
        || std::path::Path::new("/usr/lib64/libvlc.so").exists()
        || std::path::Path::new("/usr/lib/libvlc.so").exists()
    {
        if deps_lib.exists() {
            println!("cargo:rustc-link-search=native={}", deps_lib.display());
        }
        println!("cargo:rustc-link-search=native=/usr/lib64");
        println!("cargo:rustc-link-lib=dylib=vlc");
        println!("cargo:rustc-link-lib=dylib=vlccore");
        if deps_inc.join("vlc/libvlc.h").exists() {
            println!("cargo:include={}", deps_inc.display());
        }
    } else if let Ok(lib) = pkg_config::Config::new().atleast_version("3.0").probe("libvlc") {
        for p in &lib.include_paths {
            println!("cargo:include={}", p.display());
        }
    } else {
        panic!(
            "libvlc not found. Install runtime + headers \
             (`sudo dnf install vlc vlc-devel` or `sudo apt install libvlc-dev`) \
             or extract under .deps/"
        );
    }

    println!("cargo:rerun-if-changed=build.rs");
    tauri_build::build();
}

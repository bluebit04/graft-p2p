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

    // Prefer extracted stubs under .deps/, then pkg-config, then system sonames.
    if deps_lib.join("libmpv.so").exists() || std::path::Path::new("/usr/lib64/libmpv.so.2").exists()
        || std::path::Path::new("/usr/lib64/libmpv.so.1").exists()
        || std::path::Path::new("/usr/lib/libmpv.so").exists()
    {
        if deps_lib.exists() {
            println!("cargo:rustc-link-search=native={}", deps_lib.display());
        }
        println!("cargo:rustc-link-search=native=/usr/lib64");
        println!("cargo:rustc-link-lib=dylib=mpv");
        if deps_inc.join("mpv/client.h").exists() {
            println!("cargo:include={}", deps_inc.display());
        }
    } else if let Ok(lib) = pkg_config::Config::new().atleast_version("0.34").probe("mpv") {
        for p in &lib.include_paths {
            println!("cargo:include={}", p.display());
        }
    } else {
        panic!(
            "libmpv not found. Install runtime + headers              (`sudo dnf install mpv mpv-libs-devel` or `sudo apt install libmpv-dev`)              or extract under .deps/"
        );
    }

    println!("cargo:rerun-if-changed=build.rs");
    tauri_build::build();
}

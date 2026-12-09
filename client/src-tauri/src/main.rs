// Prevents additional console window on Windows in release.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

fn main() {
    #[cfg(target_os = "linux")]
    {
        // SAFETY: single-threaded before webview / libVLC init.
        unsafe {
            // libVLC 3 embed needs an X11 drawable (XWayland is fine).
            // Native Wayland is not supported until there is a libVLC windowing path.
            if std::env::var_os("GDK_BACKEND").is_none() {
                std::env::set_var("GDK_BACKEND", "x11");
            }
            // WebKitGTK + NVIDIA Wayland explicit-sync crash.
            if std::env::var_os("__NV_DISABLE_EXPLICIT_SYNC").is_none() {
                std::env::set_var("__NV_DISABLE_EXPLICIT_SYNC", "1");
            }
            // WebKitGTK + NVIDIA X11/XWayland: avoid broken GBM/dmabuf path.
            if std::env::var_os("WEBKIT_DISABLE_DMABUF_RENDERER").is_none() {
                std::env::set_var("WEBKIT_DISABLE_DMABUF_RENDERER", "1");
            }
        }
    }
    graft_desktop_lib::run();
}

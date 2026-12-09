// Prevents additional console window on Windows in release.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

fn main() {
    #[cfg(target_os = "linux")]
    {
        // SAFETY: single-threaded before webview / libmpv init.
        unsafe {
            // Prefer the session's native backend (Wayland or X11). libmpv uses
            // wid embedding on X11/XWayland and the OpenGL render API on pure Wayland.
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

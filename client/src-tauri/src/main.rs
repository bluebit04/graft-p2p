fn main() {
    #[cfg(target_os = "linux")]
    {
        // SAFETY: single-threaded before GTK and libVLC init.
        unsafe {
            if std::env::var_os("__NV_DISABLE_EXPLICIT_SYNC").is_none() {
                std::env::set_var("__NV_DISABLE_EXPLICIT_SYNC", "1");
            }
        }
    }
    graft_desktop_lib::run();
}

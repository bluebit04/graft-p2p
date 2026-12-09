//! X11 child window used as the libVLC drawable (`libvlc_media_player_set_xwindow`).
//! Requires X11 or XWayland. Native Wayland is not supported.

use anyhow::{bail, Context, Result};
use parking_lot::Mutex;
use tracing::info;
use x11rb::{
    connection::Connection,
    protocol::xproto::{
        ChangeWindowAttributesAux, ConfigureWindowAux, ConnectionExt, CreateWindowAux, EventMask,
        WindowClass,
    },
    rust_connection::RustConnection,
};

pub struct VideoSurface {
    inner: Mutex<Option<SurfaceInner>>,
}

struct SurfaceInner {
    conn: RustConnection,
    parent: u32,
    child: u32,
}

impl VideoSurface {
    pub fn new() -> Self {
        Self {
            inner: Mutex::new(None),
        }
    }

    /// Ensure a child window exists under `parent_xid`, mapped and sized.
    pub fn ensure(
        &self,
        parent_xid: u32,
        x: i32,
        y: i32,
        w: u32,
        h: u32,
    ) -> Result<u32> {
        let mut guard = self.inner.lock();
        if let Some(inner) = guard.as_mut() {
            if inner.parent != parent_xid {
                // Parent changed (unlikely); recreate.
                let _ = inner.conn.destroy_window(inner.child);
                let _ = inner.conn.flush();
                *guard = None;
            }
        }
        if guard.is_none() {
            let (conn, screen_num) = x11rb::connect(None).context("connect X11 display")?;
            let screen = &conn.setup().roots[screen_num];
            let child = conn.generate_id()?;
            let w = w.max(2);
            let h = h.max(2);
            conn.create_window(
                x11rb::COPY_DEPTH_FROM_PARENT,
                child,
                parent_xid,
                x as i16,
                y as i16,
                w as u16,
                h as u16,
                0,
                WindowClass::INPUT_OUTPUT,
                0,
                &CreateWindowAux::new()
                    .event_mask(EventMask::EXPOSURE | EventMask::STRUCTURE_NOTIFY)
                    .background_pixel(0)
                    .border_pixel(0)
                    .override_redirect(1),
            )?;
            // Black background
            conn.change_window_attributes(
                child,
                &ChangeWindowAttributesAux::new().background_pixel(0),
            )?;
            conn.map_window(child)?;
            conn.flush()?;
            info!("video surface child={child:#x} parent={parent_xid:#x}");
            let _ = screen;
            let _ = screen_num;
            *guard = Some(SurfaceInner {
                conn,
                parent: parent_xid,
                child,
            });
        }
        let inner = guard.as_mut().unwrap();
        let w = w.max(2);
        let h = h.max(2);
        inner.conn.configure_window(
            inner.child,
            &ConfigureWindowAux::new()
                .x(x)
                .y(y)
                .width(w)
                .height(h)
                .stack_mode(x11rb::protocol::xproto::StackMode::ABOVE),
        )?;
        inner.conn.map_window(inner.child)?;
        inner.conn.flush()?;
        Ok(inner.child)
    }

    pub fn hide(&self) {
        let mut guard = self.inner.lock();
        if let Some(inner) = guard.as_mut() {
            let _ = inner.conn.unmap_window(inner.child);
            let _ = inner.conn.flush();
        }
    }

    pub fn destroy(&self) {
        let mut guard = self.inner.lock();
        if let Some(inner) = guard.take() {
            let _ = inner.conn.destroy_window(inner.child);
            let _ = inner.conn.flush();
        }
    }

    pub fn xid(&self) -> Option<u32> {
        self.inner.lock().as_ref().map(|i| i.child)
    }
}

impl Drop for VideoSurface {
    fn drop(&mut self) {
        self.destroy();
    }
}

/// Read X11 window id from a Tauri window handle.
pub fn parent_xid_from_tauri(window: &tauri::WebviewWindow) -> Result<u32> {
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};
    let handle = window.window_handle().context("window handle")?;
    match handle.as_raw() {
        RawWindowHandle::Xlib(h) => Ok(h.window as u32),
        RawWindowHandle::Xcb(h) => Ok(h.window.get()),
        other => bail!("need X11 window for libVLC embed, got {other:?} (set GDK_BACKEND=x11)"),
    }
}

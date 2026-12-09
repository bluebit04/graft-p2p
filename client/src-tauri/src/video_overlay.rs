//! Video plane under the Tauri webview.
//!
//! Same overlay split as the earlier desktop client: the page stays on top and
//! receives input, and the watch hole is transparent so this widget shows
//! through. libVLC draws into memory; GTK paints that frame on the main loop.
//! No X11 window id.

use std::os::raw::{c_char, c_uint, c_void};
use std::ptr;
use std::sync::Arc;

use anyhow::{Context, Result};
use gtk::prelude::*;
use parking_lot::Mutex;

use crate::vlc_ffi::{self, libvlc_media_player_t};

struct RawFrame {
    w: u32,
    h: u32,
    pitch: usize,
    data: Vec<u8>,
}

impl RawFrame {
    fn empty() -> Self {
        Self {
            w: 0,
            h: 0,
            pitch: 0,
            data: Vec::new(),
        }
    }
}

enum Cmd {
    Bounds { x: i32, y: i32, w: u32, h: u32 },
    Hide,
    Redraw,
}

pub struct Frames {
    back: Mutex<RawFrame>,
    front: Mutex<RawFrame>,
    tx: Mutex<Option<gtk::glib::Sender<Cmd>>>,
}

impl Frames {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            back: Mutex::new(RawFrame::empty()),
            front: Mutex::new(RawFrame::empty()),
            tx: Mutex::new(None),
        })
    }

    pub fn install(self: &Arc<Self>, mp: *mut libvlc_media_player_t) {
        let opaque = Arc::as_ptr(self) as *mut c_void;
        unsafe {
            vlc_ffi::libvlc_video_set_callbacks(
                mp,
                Some(lock_cb),
                Some(unlock_cb),
                Some(display_cb),
                opaque,
            );
            vlc_ffi::libvlc_video_set_format_callbacks(mp, Some(format_cb), Some(cleanup_cb));
        }
    }

    pub fn clear(mp: *mut libvlc_media_player_t) {
        unsafe {
            vlc_ffi::libvlc_video_set_callbacks(mp, None, None, None, ptr::null_mut());
            vlc_ffi::libvlc_video_set_format_callbacks(mp, None, None);
        }
    }

    pub fn is_attached(&self) -> bool {
        self.tx.lock().is_some()
    }

    fn send(&self, cmd: Cmd) -> Result<()> {
        let tx = self.tx.lock().clone().context("video view not attached")?;
        tx.send(cmd).context("video view closed")?;
        Ok(())
    }

    /// `x,y,w,h` are physical pixels from the webview, matching `syncPlayerBounds`.
    pub fn set_bounds(&self, x: i32, y: i32, w: u32, h: u32) -> Result<()> {
        self.send(Cmd::Bounds { x, y, w, h })
    }

    pub fn hide(&self) {
        let _ = self.send(Cmd::Hide);
    }

    fn publish_and_draw(self: &Arc<Self>) {
        {
            let back = self.back.lock();
            if back.data.is_empty() {
                return;
            }
            let mut front = self.front.lock();
            front.w = back.w;
            front.h = back.h;
            front.pitch = back.pitch;
            front.data.clear();
            front.data.extend_from_slice(&back.data);
            for px in front.data.chunks_exact_mut(4) {
                px[3] = 0xff;
            }
        }
        let _ = self.send(Cmd::Redraw);
    }

    fn paint(&self, area: &gtk::DrawingArea, cr: &gtk::cairo::Context) {
        let front = self.front.lock();
        let _ = cr.set_source_rgb(0.0, 0.0, 0.0);
        let _ = cr.paint();
        if front.data.is_empty() || front.w == 0 || front.h == 0 {
            return;
        }
        let w = front.w;
        let h = front.h;
        let stride = match gtk::cairo::Format::ARgb32.stride_for_width(w) {
            Ok(s) => s,
            Err(_) => return,
        };
        let mut packed = vec![0u8; stride as usize * h as usize];
        let src_pitch = front.pitch;
        let row = (w as usize).saturating_mul(4).min(src_pitch).min(stride as usize);
        for y in 0..h as usize {
            let src = y * src_pitch;
            let dst = y * stride as usize;
            if src + row <= front.data.len() && dst + row <= packed.len() {
                packed[dst..dst + row].copy_from_slice(&front.data[src..src + row]);
            }
        }
        drop(front);
        let surface = match gtk::cairo::ImageSurface::create_for_data(
            packed,
            gtk::cairo::Format::ARgb32,
            w as i32,
            h as i32,
            stride,
        ) {
            Ok(s) => s,
            Err(_) => return,
        };
        let aw = area.allocated_width().max(1) as f64;
        let ah = area.allocated_height().max(1) as f64;
        cr.save().ok();
        cr.scale(aw / w as f64, ah / h as f64);
        let _ = cr.set_source_surface(&surface, 0.0, 0.0);
        let _ = cr.paint();
        cr.restore().ok();
    }
}

unsafe extern "C" fn format_cb(
    opaque: *mut *mut c_void,
    chroma: *mut c_char,
    width: *mut c_uint,
    height: *mut c_uint,
    pitches: *mut c_uint,
    lines: *mut c_uint,
) -> c_uint {
    unsafe {
        if opaque.is_null() || (*opaque).is_null() {
            return 0;
        }
        let frames = &*(*opaque as *const Frames);
        let w = (*width).max(2);
        let h = (*height).max(2);
        let pitch = w.saturating_mul(4);
        ptr::copy_nonoverlapping(b"RV32".as_ptr() as *const c_char, chroma, 4);
        *width = w;
        *height = h;
        *pitches = pitch;
        *lines = h;
        let mut back = frames.back.lock();
        back.w = w;
        back.h = h;
        back.pitch = pitch as usize;
        back.data
            .resize((pitch as usize).saturating_mul(h as usize), 0);
        1
    }
}

unsafe extern "C" fn cleanup_cb(_opaque: *mut c_void) {}

unsafe extern "C" fn lock_cb(opaque: *mut c_void, planes: *mut *mut c_void) -> *mut c_void {
    unsafe {
        let frames = &*(opaque as *const Frames);
        let mut back = frames.back.lock();
        if back.data.is_empty() {
            return ptr::null_mut();
        }
        // VLC writes this buffer after lock returns and before display. Format
        // changes are not concurrent with that write.
        *planes = back.data.as_mut_ptr() as *mut c_void;
        opaque
    }
}

unsafe extern "C" fn unlock_cb(
    _opaque: *mut c_void,
    _picture: *mut c_void,
    _planes: *const *mut c_void,
) {
}

unsafe extern "C" fn display_cb(opaque: *mut c_void, _picture: *mut c_void) {
    if opaque.is_null() {
        return;
    }
    unsafe {
        Arc::increment_strong_count(opaque as *const Frames);
        let frames = Arc::from_raw(opaque as *const Frames);
        frames.publish_and_draw();
    }
}

/// Wrap the webview the same way the previous overlay did, and place the
/// video widget in the watch rectangle.
pub fn attach(gtk_window: &gtk::ApplicationWindow, frames: &Arc<Frames>) -> Result<()> {
    if frames.is_attached() {
        return Ok(());
    }
    let (tx, rx) = gtk::glib::MainContext::channel(gtk::glib::Priority::DEFAULT);
    *frames.tx.lock() = Some(tx);

    let area = gtk::DrawingArea::new();
    area.set_can_focus(false);
    area.set_hexpand(false);
    area.set_vexpand(false);
    area.set_halign(gtk::Align::Start);
    area.set_valign(gtk::Align::Start);
    area.set_visible(false);

    if let Some(webview) = gtk_window.child() {
        let overlay = gtk::Overlay::new();
        gtk_window.set_child(Some(&overlay));
        overlay.set_child(Some(&webview));
        webview.set_hexpand(true);
        webview.set_vexpand(true);
        overlay.add_overlay(&area);
    } else {
        gtk_window.set_child(Some(&area));
    }

    let paint = Arc::clone(frames);
    area.connect_draw(move |area, cr| {
        paint.paint(area, cr);
        gtk::glib::Propagation::Proceed
    });

    let area_cmds = area.clone();
    rx.attach(None, move |cmd| {
        match cmd {
            Cmd::Bounds { x, y, w, h } => {
                let scale = area_cmds.scale_factor().max(1);
                area_cmds.set_margin_start(x / scale);
                area_cmds.set_margin_top(y / scale);
                area_cmds.set_size_request((w as i32 / scale).max(2), (h as i32 / scale).max(2));
                area_cmds.set_visible(true);
                area_cmds.queue_draw();
            }
            Cmd::Hide => area_cmds.set_visible(false),
            Cmd::Redraw => area_cmds.queue_draw(),
        }
        gtk::glib::ControlFlow::Continue
    });
    Ok(())
}

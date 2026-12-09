//! Wayland path: a `gtk::GLArea` that hosts libmpv's OpenGL render API.
//!
//! Attached as an overlay under the Tauri webview so the page can keep the
//! watch viewport transparent without forcing `GDK_BACKEND=x11`.

use std::os::raw::{c_char, c_void};
use std::ptr;
use std::sync::Arc;

use anyhow::Result;
use gtk::prelude::*;
use tracing::{info, warn};

use crate::player::MpvPlayer;

/// Create and show a GLArea on `gtk_window`, wiring realize/render to `player`.
pub fn attach(gtk_window: &gtk::ApplicationWindow, player: Arc<MpvPlayer>) -> Result<gtk::GLArea> {
    let area = gtk::GLArea::new();
    area.set_auto_render(true);
    area.set_has_depth_buffer(false);
    area.set_has_stencil_buffer(false);
    area.set_hexpand(true);
    area.set_vexpand(true);
    area.set_can_focus(false);

    if let Some(webview) = gtk_window.child() {
        let overlay = gtk::Overlay::new();
        gtk_window.set_child(Some(&overlay));
        // Video plane underneath; webview on top (transparent CSS in the watch
        // viewport lets frames show through while still receiving input).
        overlay.set_child(Some(&area));
        overlay.add_overlay(&webview);
        webview.set_hexpand(true);
        webview.set_vexpand(true);
    } else {
        gtk_window.set_child(Some(&area));
    }

    let player_realize = player.clone();
    area.connect_realize(move |area| {
        area.make_current();
        if let Some(err) = area.error() {
            warn!("GLArea realize error: {err}");
            return;
        }
        unsafe extern "C" fn loader(
            _ctx: *mut c_void,
            name: *const c_char,
        ) -> *mut c_void {
            unsafe { libc::dlsym(std::ptr::null_mut(), name) }
        }
        if let Err(err) =
            unsafe { player_realize.init_render_context(loader, ptr::null_mut()) }
        {
            warn!("mpv render context: {err:#}");
        } else {
            info!("GLArea realized; mpv render context attached");
        }
    });

    let player_render = player.clone();
    area.connect_render(move |area, _gl_ctx| {
        area.make_current();
        let w = area.allocated_width().max(1);
        let h = area.allocated_height().max(1);
        if let Err(err) = player_render.render_fbo(0, w, h) {
            warn!("mpv render: {err:#}");
        }
        gtk::glib::Propagation::Stop
    });

    let area_tick = area.clone();
    gtk::glib::timeout_add_local(std::time::Duration::from_millis(16), move || {
        area_tick.queue_render();
        gtk::glib::ControlFlow::Continue
    });

    area.show();
    Ok(area)
}

//! Embedded libmpv player.
//!
//! On X11 / XWayland we set `wid` to a child window (same layout as the old
//! libVLC path). On pure Wayland we drive libmpv's OpenGL render API into a
//! `gtk::GLArea` overlay so embedding works without forcing `GDK_BACKEND=x11`.

use std::ffi::{CStr, CString};
use std::os::raw::{c_char, c_int, c_void};
use std::ptr;

use anyhow::{Context, Result, bail};
use parking_lot::Mutex;
use serde_json::{Value, json};
use tracing::{info, warn};

use crate::mpv_ffi::{self, mpv_handle, mpv_render_context};
use crate::surface::VideoSurface;

pub struct MpvPlayer {
    handle: *mut mpv_handle,
    render: Mutex<*mut mpv_render_context>,
    surface: VideoSurface,
    hwdec: Mutex<String>,
    parent_xid: Mutex<Option<u32>>,
    muted: Mutex<bool>,
    /// True when we are using the OpenGL render API (Wayland path).
    use_render: bool,
}

unsafe impl Send for MpvPlayer {}
unsafe impl Sync for MpvPlayer {}

impl MpvPlayer {
    pub fn new() -> Result<Self> {
        let handle = unsafe { mpv_ffi::mpv_create() };
        if handle.is_null() {
            bail!("mpv_create failed");
        }
        let use_render = std::env::var_os("WAYLAND_DISPLAY").is_some()
            && std::env::var_os("DISPLAY").is_none();
        // Keep the player quiet and network-friendly for HLS.
        set_opt(handle, "terminal", "no")?;
        set_opt(handle, "msg-level", "all=error")?;
        set_opt(handle, "keep-open", "yes")?;
        set_opt(handle, "idle", "yes")?;
        set_opt(handle, "osc", "no")?;
        set_opt(handle, "input-default-bindings", "no")?;
        set_opt(handle, "input-vo-keyboard", "no")?;
        set_opt(handle, "cache", "yes")?;
        set_opt(handle, "demuxer-max-bytes", "64MiB")?;
        if use_render {
            set_opt(handle, "vo", "libmpv")?;
            info!("libmpv: Wayland session — OpenGL render API");
        } else {
            // X11 / XWayland: embed into the child window via wid.
            set_opt(handle, "vo", "x11")?;
            info!("libmpv: X11/XWayland — wid embedding");
        }
        let rc = unsafe { mpv_ffi::mpv_initialize(handle) };
        if rc < 0 {
            unsafe { mpv_ffi::mpv_destroy(handle) };
            bail!("mpv_initialize: {}", mpv_err(rc));
        }
        Ok(Self {
            handle,
            render: Mutex::new(ptr::null_mut()),
            surface: VideoSurface::new(),
            hwdec: Mutex::new("auto".into()),
            parent_xid: Mutex::new(None),
            muted: Mutex::new(false),
            use_render,
        })
    }

    pub fn uses_render_api(&self) -> bool {
        self.use_render
    }

    pub fn set_hwdec(&self, hwdec: &str) {
        let v = normalize_hwdec(hwdec);
        *self.hwdec.lock() = v.clone();
        let _ = set_prop_str(self.handle, "hwdec", &v);
    }

    pub fn set_parent_xid(&self, xid: u32) {
        *self.parent_xid.lock() = Some(xid);
        if !self.use_render {
            let _ = set_prop_str(self.handle, "wid", &format!("{xid}"));
        }
    }

    /// Attach an OpenGL render context. `get_proc_address` must be a loader for
    /// the current GL context (from a realized `gtk::GLArea`).
    pub unsafe fn init_render_context(
        &self,
        get_proc_address: unsafe extern "C" fn(*mut c_void, *const c_char) -> *mut c_void,
        ctx: *mut c_void,
    ) -> Result<()> {
        if !self.use_render {
            return Ok(());
        }
        let mut render = self.render.lock();
        if !render.is_null() {
            return Ok(());
        }
        let mut init = mpv_ffi::mpv_opengl_init_params {
            get_proc_address: Some(get_proc_address),
            get_proc_address_ctx: ctx,
        };
        let api = CString::new(mpv_ffi::MPV_RENDER_API_TYPE_OPENGL).unwrap();
        let mut params = [
            mpv_ffi::mpv_render_param {
                type_: mpv_ffi::MPV_RENDER_PARAM_API_TYPE,
                data: api.as_ptr() as *mut c_void,
            },
            mpv_ffi::mpv_render_param {
                type_: mpv_ffi::MPV_RENDER_PARAM_OPENGL_INIT_PARAMS,
                data: &mut init as *mut _ as *mut c_void,
            },
            mpv_ffi::mpv_render_param {
                type_: mpv_ffi::MPV_RENDER_PARAM_INVALID,
                data: ptr::null_mut(),
            },
        ];
        let mut out: *mut mpv_render_context = ptr::null_mut();
        let rc = unsafe {
            mpv_ffi::mpv_render_context_create(&mut out, self.handle, params.as_mut_ptr())
        };
        if rc < 0 {
            bail!("mpv_render_context_create: {}", mpv_err(rc));
        }
        *render = out;
        info!("libmpv OpenGL render context ready");
        Ok(())
    }

    /// Draw the current frame into the given FBO (Wayland / GLArea path).
    pub fn render_fbo(&self, fbo: c_int, w: c_int, h: c_int) -> Result<()> {
        let render = *self.render.lock();
        if render.is_null() {
            return Ok(());
        }
        let mut fbo_p = mpv_ffi::mpv_opengl_fbo {
            fbo,
            w,
            h,
            internal_format: 0,
        };
        let mut flip: c_int = 1;
        let mut params = [
            mpv_ffi::mpv_render_param {
                type_: mpv_ffi::MPV_RENDER_PARAM_OPENGL_FBO,
                data: &mut fbo_p as *mut _ as *mut c_void,
            },
            mpv_ffi::mpv_render_param {
                type_: mpv_ffi::MPV_RENDER_PARAM_FLIP_Y,
                data: &mut flip as *mut _ as *mut c_void,
            },
            mpv_ffi::mpv_render_param {
                type_: mpv_ffi::MPV_RENDER_PARAM_INVALID,
                data: ptr::null_mut(),
            },
        ];
        let rc = unsafe { mpv_ffi::mpv_render_context_render(render, params.as_mut_ptr()) };
        if rc < 0 {
            bail!("mpv_render_context_render: {}", mpv_err(rc));
        }
        Ok(())
    }

    pub fn set_bounds(&self, x: i32, y: i32, w: u32, h: u32) -> Result<()> {
        if self.use_render {
            // GLArea is sized by the frontend overlay; nothing to do for wid.
            let _ = (x, y, w, h);
            return Ok(());
        }
        let parent = self
            .parent_xid
            .lock()
            .ok_or_else(|| anyhow::anyhow!("parent XID not set (main window)"))?;
        let child = self.surface.ensure(parent, x, y, w, h)?;
        set_prop_str(self.handle, "wid", &format!("{child}"))?;
        Ok(())
    }

    pub fn hide_surface(&self) {
        self.surface.hide();
    }

    pub fn load(&self, url: &str) -> Result<()> {
        let hw = self.hwdec.lock().clone();
        let _ = set_prop_str(self.handle, "hwdec", &hw);
        if !self.use_render {
            if let Some(child) = self.surface.xid() {
                let _ = set_prop_str(self.handle, "wid", &format!("{child}"));
            } else if let Some(parent) = *self.parent_xid.lock() {
                let _ = set_prop_str(self.handle, "wid", &format!("{parent}"));
            }
        }
        cmd(self.handle, &["loadfile", url, "replace"])?;
        Ok(())
    }

    pub fn play(&self) -> Result<()> {
        set_prop_flag(self.handle, "pause", false)
    }

    pub fn pause(&self) -> Result<()> {
        set_prop_flag(self.handle, "pause", true)
    }

    pub fn toggle_pause(&self) -> Result<()> {
        let paused = get_prop_flag(self.handle, "pause").unwrap_or(true);
        set_prop_flag(self.handle, "pause", !paused)
    }

    pub fn seek(&self, seconds: f64) -> Result<()> {
        set_prop_f64(self.handle, "time-pos", seconds.max(0.0))
    }

    pub fn seek_relative(&self, delta: f64) -> Result<()> {
        let cur = get_prop_f64(self.handle, "time-pos").unwrap_or(0.0);
        set_prop_f64(self.handle, "time-pos", (cur + delta).max(0.0))
    }

    pub fn set_volume(&self, vol: f64) -> Result<()> {
        set_prop_f64(self.handle, "volume", vol.clamp(0.0, 200.0))
    }

    pub fn set_mute(&self, mute: bool) -> Result<()> {
        *self.muted.lock() = mute;
        set_prop_flag(self.handle, "mute", mute)
    }

    pub fn set_speed(&self, speed: f64) -> Result<()> {
        set_prop_f64(self.handle, "speed", speed.clamp(0.25, 4.0))
    }

    pub fn set_aid(&self, id: i64) -> Result<()> {
        set_prop_i64(self.handle, "aid", id)
    }

    pub fn set_sid(&self, id: i64) -> Result<()> {
        set_prop_i64(self.handle, "sid", id)
    }

    pub fn fullscreen(&self, on: bool) -> Result<()> {
        set_prop_flag(self.handle, "fullscreen", on)
    }

    pub fn stop(&self) {
        let _ = cmd(self.handle, &["stop"]);
        self.surface.hide();
    }

    pub fn stats(&self) -> Result<Value> {
        let pause = get_prop_flag(self.handle, "pause").unwrap_or(true);
        let time_pos = get_prop_f64(self.handle, "time-pos");
        let duration = get_prop_f64(self.handle, "duration");
        let volume = get_prop_f64(self.handle, "volume").unwrap_or(100.0);
        let mute = get_prop_flag(self.handle, "mute").unwrap_or(false) || *self.muted.lock();
        let speed = get_prop_f64(self.handle, "speed").unwrap_or(1.0);
        let width = get_prop_i64(self.handle, "width").unwrap_or(0);
        let height = get_prop_i64(self.handle, "height").unwrap_or(0);
        let aid = get_prop_i64(self.handle, "aid").unwrap_or(-1);
        let sid = get_prop_i64(self.handle, "sid").unwrap_or(-1);
        Ok(json!({
            "pause": pause,
            "time_pos": time_pos.map(Value::from).unwrap_or(Value::Null),
            "duration": duration.map(Value::from).unwrap_or(Value::Null),
            "volume": volume,
            "mute": mute,
            "speed": speed,
            "video_codec": Value::Null,
            "width": if width == 0 { Value::Null } else { json!(width) },
            "height": if height == 0 { Value::Null } else { json!(height) },
            "dropped_frames": Value::Null,
            "buffer_secs": Value::Null,
            "aid": aid,
            "sid": sid,
            "audio_tracks": [],
            "spu_tracks": [],
            "hwdec": self.hwdec.lock().clone(),
            "backend": if self.use_render { "mpv-render" } else { "mpv-wid" },
        }))
    }
}

impl Drop for MpvPlayer {
    fn drop(&mut self) {
        self.stop();
        self.surface.destroy();
        let render = *self.render.lock();
        if !render.is_null() {
            unsafe { mpv_ffi::mpv_render_context_free(render) };
        }
        if !self.handle.is_null() {
            unsafe { mpv_ffi::mpv_terminate_destroy(self.handle) };
        }
    }
}

fn set_opt(h: *mut mpv_handle, name: &str, val: &str) -> Result<()> {
    let n = CString::new(name)?;
    let v = CString::new(val)?;
    let rc = unsafe { mpv_ffi::mpv_set_option_string(h, n.as_ptr(), v.as_ptr()) };
    if rc < 0 {
        bail!("mpv_set_option_string {name}: {}", mpv_err(rc));
    }
    Ok(())
}

fn set_prop_str(h: *mut mpv_handle, name: &str, val: &str) -> Result<()> {
    let n = CString::new(name)?;
    let v = CString::new(val)?;
    let rc = unsafe { mpv_ffi::mpv_set_property_string(h, n.as_ptr(), v.as_ptr()) };
    if rc < 0 {
        // Non-fatal for properties that may be unavailable mid-stream.
        warn!("mpv_set_property_string {name}: {}", mpv_err(rc));
    }
    Ok(())
}

fn set_prop_flag(h: *mut mpv_handle, name: &str, val: bool) -> Result<()> {
    let n = CString::new(name)?;
    let mut v: c_int = if val { 1 } else { 0 };
    let rc = unsafe {
        mpv_ffi::mpv_set_property(
            h,
            n.as_ptr(),
            mpv_ffi::MPV_FORMAT_FLAG,
            &mut v as *mut _ as *mut c_void,
        )
    };
    if rc < 0 {
        bail!("mpv set {name}: {}", mpv_err(rc));
    }
    Ok(())
}

fn set_prop_f64(h: *mut mpv_handle, name: &str, val: f64) -> Result<()> {
    let n = CString::new(name)?;
    let mut v = val;
    let rc = unsafe {
        mpv_ffi::mpv_set_property(
            h,
            n.as_ptr(),
            mpv_ffi::MPV_FORMAT_DOUBLE,
            &mut v as *mut _ as *mut c_void,
        )
    };
    if rc < 0 {
        bail!("mpv set {name}: {}", mpv_err(rc));
    }
    Ok(())
}

fn set_prop_i64(h: *mut mpv_handle, name: &str, val: i64) -> Result<()> {
    let n = CString::new(name)?;
    let mut v = val;
    let rc = unsafe {
        mpv_ffi::mpv_set_property(
            h,
            n.as_ptr(),
            mpv_ffi::MPV_FORMAT_INT64,
            &mut v as *mut _ as *mut c_void,
        )
    };
    if rc < 0 {
        bail!("mpv set {name}: {}", mpv_err(rc));
    }
    Ok(())
}

fn get_prop_flag(h: *mut mpv_handle, name: &str) -> Result<bool> {
    let n = CString::new(name)?;
    let mut v: c_int = 0;
    let rc = unsafe {
        mpv_ffi::mpv_get_property(
            h,
            n.as_ptr(),
            mpv_ffi::MPV_FORMAT_FLAG,
            &mut v as *mut _ as *mut c_void,
        )
    };
    if rc < 0 {
        bail!("mpv get {name}: {}", mpv_err(rc));
    }
    Ok(v != 0)
}

fn get_prop_f64(h: *mut mpv_handle, name: &str) -> Result<f64> {
    let n = CString::new(name)?;
    let mut v: f64 = 0.0;
    let rc = unsafe {
        mpv_ffi::mpv_get_property(
            h,
            n.as_ptr(),
            mpv_ffi::MPV_FORMAT_DOUBLE,
            &mut v as *mut _ as *mut c_void,
        )
    };
    if rc < 0 {
        bail!("mpv get {name}: {}", mpv_err(rc));
    }
    Ok(v)
}

fn get_prop_i64(h: *mut mpv_handle, name: &str) -> Result<i64> {
    let n = CString::new(name)?;
    let mut v: i64 = 0;
    let rc = unsafe {
        mpv_ffi::mpv_get_property(
            h,
            n.as_ptr(),
            mpv_ffi::MPV_FORMAT_INT64,
            &mut v as *mut _ as *mut c_void,
        )
    };
    if rc < 0 {
        bail!("mpv get {name}: {}", mpv_err(rc));
    }
    Ok(v)
}

fn cmd(h: *mut mpv_handle, args: &[&str]) -> Result<()> {
    let c_args: Vec<CString> = args
        .iter()
        .map(|s| CString::new(*s))
        .collect::<Result<_, _>>()
        .context("mpv command arg")?;
    let mut ptrs: Vec<*const c_char> = c_args.iter().map(|s| s.as_ptr()).collect();
    ptrs.push(ptr::null());
    let rc = unsafe { mpv_ffi::mpv_command(h, ptrs.as_ptr()) };
    if rc < 0 {
        bail!("mpv_command: {}", mpv_err(rc));
    }
    Ok(())
}

fn mpv_err(code: c_int) -> String {
    let p = unsafe { mpv_ffi::mpv_error_string(code) };
    if p.is_null() {
        format!("error {code}")
    } else {
        unsafe { CStr::from_ptr(p).to_string_lossy().into_owned() }
    }
}

fn normalize_hwdec(s: &str) -> String {
    match s {
        "auto-safe" | "auto" | "any" => "auto".into(),
        "no" | "none" => "no".into(),
        "nvdec" => "nvdec".into(),
        "vaapi" => "vaapi".into(),
        "vdpau" => "vdpau".into(),
        "cuda" => "nvdec".into(),
        other => other.to_string(),
    }
}

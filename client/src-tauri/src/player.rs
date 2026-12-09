//! libVLC 4 playback. Video is drawn by [`crate::ui::gl_video::GlVideo`].

use std::ffi::{CStr, CString};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};

use anyhow::{bail, Context, Result};
use parking_lot::Mutex;
use serde_json::{json, Value};
use tracing::{info, warn};

use crate::ui::gl_video::GlVideo;
use crate::vlc_ffi::{self, libvlc_instance_t, libvlc_media_player_t, TRACK_AUDIO, TRACK_TEXT};

pub struct VlcPlayer {
    instance: *mut libvlc_instance_t,
    mp: *mut libvlc_media_player_t,
    gl: GlVideo,
    hwdec: Mutex<String>,
    muted: AtomicBool,
    volume: AtomicI32,
}

unsafe impl Send for VlcPlayer {}
unsafe impl Sync for VlcPlayer {}

impl VlcPlayer {
    pub fn new() -> Result<Self> {
        set_plugin_path();
        let args = [
            CString::new("--no-video-title-show").unwrap(),
            CString::new("--quiet").unwrap(),
            CString::new("--network-caching=1000").unwrap(),
        ];
        let argv: Vec<*const libc::c_char> = args.iter().map(|s| s.as_ptr()).collect();
        let instance = unsafe { vlc_ffi::libvlc_new(argv.len() as i32, argv.as_ptr()) };
        if instance.is_null() {
            bail!("libvlc_new failed: {}", vlc_error());
        }
        let mp = unsafe { vlc_ffi::libvlc_media_player_new(instance, std::ptr::null(), std::ptr::null_mut()) };
        if mp.is_null() {
            unsafe { vlc_ffi::libvlc_release(instance) };
            bail!("libvlc_media_player_new failed: {}", vlc_error());
        }
        Ok(Self {
            instance,
            mp,
            gl: GlVideo::new(),
            hwdec: Mutex::new("any".into()),
            muted: AtomicBool::new(false),
            volume: AtomicI32::new(100),
        })
    }

    pub fn widget(&self) -> &gtk::GLArea {
        self.gl.widget()
    }

    pub fn swap_count(&self) -> u64 {
        self.gl.swap_count()
    }

    pub fn set_flip_v(&self, flip: bool) {
        self.gl.set_flip_v(flip);
    }

    pub fn set_hwdec(&self, hwdec: &str) {
        *self.hwdec.lock() = normalize_hwdec(hwdec);
    }

    pub fn load(&self, url: &str) -> Result<()> {
        self.gl.install(self.mp)?;
        let c_url = CString::new(url).context("url")?;
        let media = unsafe { vlc_ffi::libvlc_media_new_location(c_url.as_ptr()) };
        if media.is_null() {
            bail!("libvlc_media_new_location failed: {}", vlc_error());
        }
        let hw = self.hwdec.lock().clone();
        let opt = CString::new(format!(":avcodec-hw={hw}")).unwrap();
        unsafe {
            vlc_ffi::libvlc_media_add_option(media, opt.as_ptr());
            vlc_ffi::libvlc_media_player_set_media(self.mp, media);
            vlc_ffi::libvlc_media_release(media);
            if vlc_ffi::libvlc_media_player_play(self.mp) != 0 {
                warn!("libvlc play returned error: {}", vlc_error());
            }
        }
        Ok(())
    }

    pub fn play(&self) -> Result<()> {
        unsafe {
            vlc_ffi::libvlc_media_player_set_pause(self.mp, 0);
            if !vlc_ffi::libvlc_media_player_is_playing(self.mp) {
                let _ = vlc_ffi::libvlc_media_player_play(self.mp);
            }
        }
        Ok(())
    }

    pub fn pause(&self) -> Result<()> {
        unsafe { vlc_ffi::libvlc_media_player_set_pause(self.mp, 1) };
        Ok(())
    }

    pub fn toggle_pause(&self) -> Result<()> {
        unsafe {
            if vlc_ffi::libvlc_media_player_is_playing(self.mp) {
                vlc_ffi::libvlc_media_player_set_pause(self.mp, 1);
            } else {
                vlc_ffi::libvlc_media_player_set_pause(self.mp, 0);
                let _ = vlc_ffi::libvlc_media_player_play(self.mp);
            }
        }
        Ok(())
    }

    pub fn seek(&self, seconds: f64) -> Result<()> {
        let us = (seconds.max(0.0) * 1_000_000.0) as i64;
        unsafe {
            let _ = vlc_ffi::libvlc_media_player_set_time(self.mp, us, false);
        }
        Ok(())
    }

    pub fn seek_relative(&self, delta: f64) -> Result<()> {
        unsafe {
            let cur = vlc_ffi::libvlc_media_player_get_time(self.mp);
            if cur < 0 {
                return Ok(());
            }
            let next = (cur as f64 + delta * 1_000_000.0).max(0.0) as i64;
            let _ = vlc_ffi::libvlc_media_player_set_time(self.mp, next, false);
        }
        Ok(())
    }

    pub fn set_volume(&self, vol: f64) -> Result<()> {
        let v = vol.clamp(0.0, 200.0) as i32;
        self.volume.store(v, Ordering::Relaxed);
        unsafe {
            let _ = vlc_ffi::libvlc_audio_set_volume(self.mp, v);
        }
        Ok(())
    }

    pub fn set_mute(&self, mute: bool) -> Result<()> {
        self.muted.store(mute, Ordering::Relaxed);
        unsafe { vlc_ffi::libvlc_audio_set_mute(self.mp, if mute { 1 } else { 0 }) };
        Ok(())
    }

    pub fn set_speed(&self, speed: f64) -> Result<()> {
        unsafe {
            let _ = vlc_ffi::libvlc_media_player_set_rate(self.mp, speed.clamp(0.25, 4.0) as f32);
        }
        Ok(())
    }

    pub fn set_aid(&self, id: i64) -> Result<()> {
        select_track(self.mp, TRACK_AUDIO, id);
        Ok(())
    }

    pub fn set_sid(&self, id: i64) -> Result<()> {
        select_track(self.mp, TRACK_TEXT, id);
        Ok(())
    }

    pub fn fullscreen(&self, on: bool) -> Result<()> {
        self.gl.set_window_fullscreen(on);
        Ok(())
    }

    pub fn stop(&self) {
        unsafe {
            let _ = vlc_ffi::libvlc_media_player_stop_async(self.mp);
        }
    }

    pub fn stats(&self) -> Result<Value> {
        unsafe {
            let state = vlc_ffi::libvlc_media_player_get_state(self.mp);
            // libvlc_state_t in this libVLC 4: Playing = 2, Paused = 3.
            let playing = state == 2;
            let time_us = vlc_ffi::libvlc_media_player_get_time(self.mp);
            let len_us = vlc_ffi::libvlc_media_player_get_length(self.mp);
            let reported_volume = vlc_ffi::libvlc_audio_get_volume(self.mp);
            let volume = if reported_volume >= 0 {
                reported_volume
            } else {
                self.volume.load(Ordering::Relaxed)
            };
            let reported_mute = vlc_ffi::libvlc_audio_get_mute(self.mp);
            let mute = if reported_mute < 0 {
                self.muted.load(Ordering::Relaxed)
            } else {
                reported_mute != 0
            };
            let speed = vlc_ffi::libvlc_media_player_get_rate(self.mp);
            let mut w = 0u32;
            let mut h = 0u32;
            let _ = vlc_ffi::libvlc_video_get_size(self.mp, 0, &mut w, &mut h);
            Ok(json!({
                "pause": !playing,
                "time_pos": if time_us < 0 { Value::Null } else { json!(time_us as f64 / 1_000_000.0) },
                "duration": if len_us < 0 { Value::Null } else { json!(len_us as f64 / 1_000_000.0) },
                "volume": volume,
                "mute": mute,
                "speed": speed,
                "video_codec": Value::Null,
                "width": if w == 0 { Value::Null } else { json!(w) },
                "height": if h == 0 { Value::Null } else { json!(h) },
                "dropped_frames": Value::Null,
                "buffer_secs": Value::Null,
                "audio_tracks": track_list(self.mp, TRACK_AUDIO),
                "spu_tracks": track_list(self.mp, TRACK_TEXT),
                "hwdec": self.hwdec.lock().clone(),
                "state": state,
            }))
        }
    }
}

impl Drop for VlcPlayer {
    fn drop(&mut self) {
        unsafe {
            if !self.mp.is_null() {
                let _ = vlc_ffi::libvlc_media_player_stop_async(self.mp);
                vlc_ffi::libvlc_media_player_release(self.mp);
            }
            if !self.instance.is_null() {
                vlc_ffi::libvlc_release(self.instance);
            }
        }
    }
}

fn select_track(mp: *mut libvlc_media_player_t, kind: i32, id: i64) {
    unsafe {
        if id < 0 {
            vlc_ffi::libvlc_media_player_unselect_track_type(mp, kind);
            return;
        }
        let list = vlc_ffi::libvlc_media_player_get_tracklist(mp, kind, false);
        if list.is_null() {
            return;
        }
        let count = vlc_ffi::libvlc_media_tracklist_count(list);
        for i in 0..count {
            let track = vlc_ffi::libvlc_media_tracklist_at(list, i);
            if !track.is_null() && (*track).i_id as i64 == id {
                vlc_ffi::libvlc_media_player_select_track(mp, track);
                break;
            }
        }
        vlc_ffi::libvlc_media_tracklist_delete(list);
    }
}

fn track_list(mp: *mut libvlc_media_player_t, kind: i32) -> Value {
    let mut out = Vec::new();
    unsafe {
        let list = vlc_ffi::libvlc_media_player_get_tracklist(mp, kind, false);
        if list.is_null() {
            return Value::Array(out);
        }
        let count = vlc_ffi::libvlc_media_tracklist_count(list);
        for i in 0..count {
            let track = vlc_ffi::libvlc_media_tracklist_at(list, i);
            if track.is_null() {
                continue;
            }
            let id = (*track).i_id;
            let name = if (*track).psz_name.is_null() {
                String::new()
            } else {
                CStr::from_ptr((*track).psz_name).to_string_lossy().into_owned()
            };
            out.push(json!({"id": id, "name": name}));
        }
        vlc_ffi::libvlc_media_tracklist_delete(list);
    }
    Value::Array(out)
}

fn vlc_error() -> String {
    unsafe {
        let msg = vlc_ffi::libvlc_errmsg();
        if msg.is_null() {
            "unknown libvlc error".into()
        } else {
            CStr::from_ptr(msg).to_string_lossy().into_owned()
        }
    }
}

fn set_plugin_path() {
    if std::env::var_os("VLC_PLUGIN_PATH").is_some() {
        return;
    }
    if let Some(dir) = plugin_dir() {
        // SAFETY: called once on the main thread before libvlc_new.
        info!(path = %dir.display(), "using VLC plugins");
        unsafe { std::env::set_var("VLC_PLUGIN_PATH", &dir) };
    } else {
        warn!("VLC plugin directory was not found; libvlc_new will fail to load codecs");
    }
}

fn plugin_dir() -> Option<PathBuf> {
    let mut dir = std::env::current_exe().ok()?.parent()?.to_path_buf();
    for _ in 0..8 {
        let candidate = dir.join(".deps/usr/lib64/vlc/plugins");
        if candidate.is_dir() {
            return Some(candidate);
        }
        if !dir.pop() {
            break;
        }
    }
    None
}

fn normalize_hwdec(s: &str) -> String {
    match s {
        "auto-safe" | "auto" | "any" => "any".into(),
        "no" | "none" => "none".into(),
        "nvdec" | "cuda" => "nvdec".into(),
        "vaapi" => "vaapi".into(),
        "vdpau" => "vdpau".into(),
        other => other.to_string(),
    }
}

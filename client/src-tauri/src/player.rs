//! Embedded libVLC player (X11 drawable under Watch viewport).

use std::ffi::{CStr, CString};

use anyhow::{bail, Context, Result};
use parking_lot::Mutex;
use serde_json::{json, Value};
use tracing::{info, warn};

use crate::{
    surface::VideoSurface,
    vlc_ffi::{self, libvlc_instance_t, libvlc_media_player_t, libvlc_state_t},
};

pub struct VlcPlayer {
    instance: *mut libvlc_instance_t,
    mp: Mutex<*mut libvlc_media_player_t>,
    surface: VideoSurface,
    hwdec: Mutex<String>,
    parent_xid: Mutex<Option<u32>>,
    muted: Mutex<bool>,
}

// libvlc instance/player are used from the Tauri async runtime; we serialize via Mutex.
unsafe impl Send for VlcPlayer {}
unsafe impl Sync for VlcPlayer {}

impl VlcPlayer {
    pub fn new() -> Result<Self> {
        let args: Vec<CString> = [
            "--no-video-title-show",
            "--quiet",
            "--network-caching=1000",
        ]
        .into_iter()
        .map(CString::new)
        .collect::<Result<_, _>>()?;
        let argv: Vec<*const i8> = args.iter().map(|s| s.as_ptr()).collect();
        let instance = unsafe { vlc_ffi::libvlc_new(argv.len() as i32, argv.as_ptr()) };
        if instance.is_null() {
            let err = unsafe { vlc_ffi::libvlc_errmsg() };
            let msg = if err.is_null() {
                "libvlc_new failed".into()
            } else {
                unsafe { CStr::from_ptr(err).to_string_lossy().into_owned() }
            };
            bail!("{msg}");
        }
        let mp = unsafe { vlc_ffi::libvlc_media_player_new(instance) };
        if mp.is_null() {
            unsafe { vlc_ffi::libvlc_release(instance) };
            bail!("libvlc_media_player_new failed");
        }
        info!("libvlc media player ready");
        Ok(Self {
            instance,
            mp: Mutex::new(mp),
            surface: VideoSurface::new(),
            hwdec: Mutex::new("any".into()),
            parent_xid: Mutex::new(None),
            muted: Mutex::new(false),
        })
    }

    pub fn set_hwdec(&self, hwdec: &str) {
        *self.hwdec.lock() = normalize_hwdec(hwdec);
    }

    pub fn set_parent_xid(&self, xid: u32) {
        *self.parent_xid.lock() = Some(xid);
    }

    pub fn set_bounds(&self, x: i32, y: i32, w: u32, h: u32) -> Result<()> {
        let parent = self
            .parent_xid
            .lock()
            .ok_or_else(|| anyhow::anyhow!("parent XID not set (main window)"))?;
        let child = self.surface.ensure(parent, x, y, w, h)?;
        let mp = *self.mp.lock();
        unsafe { vlc_ffi::libvlc_media_player_set_xwindow(mp, child) };
        Ok(())
    }

    pub fn hide_surface(&self) {
        self.surface.hide();
    }

    pub fn load(&self, url: &str) -> Result<()> {
        let c_url = CString::new(url).context("url")?;
        let media = unsafe { vlc_ffi::libvlc_media_new_location(self.instance, c_url.as_ptr()) };
        if media.is_null() {
            bail!("libvlc_media_new_location failed");
        }
        let hw = self.hwdec.lock().clone();
        let opt = CString::new(format!(":avcodec-hw={hw}")).unwrap();
        unsafe {
            vlc_ffi::libvlc_media_add_option(media, opt.as_ptr());
            let mp = *self.mp.lock();
            if let Some(child) = self.surface.xid() {
                vlc_ffi::libvlc_media_player_set_xwindow(mp, child);
            }
            vlc_ffi::libvlc_media_player_set_media(mp, media);
            vlc_ffi::libvlc_media_release(media);
            if vlc_ffi::libvlc_media_player_play(mp) != 0 {
                warn!("libvlc play returned error");
            }
        }
        Ok(())
    }

    pub fn play(&self) -> Result<()> {
        let mp = *self.mp.lock();
        unsafe {
            vlc_ffi::libvlc_media_player_set_pause(mp, 0);
            if vlc_ffi::libvlc_media_player_is_playing(mp) == 0 {
                let _ = vlc_ffi::libvlc_media_player_play(mp);
            }
        }
        Ok(())
    }

    pub fn pause(&self) -> Result<()> {
        let mp = *self.mp.lock();
        unsafe { vlc_ffi::libvlc_media_player_set_pause(mp, 1) };
        Ok(())
    }

    pub fn toggle_pause(&self) -> Result<()> {
        let mp = *self.mp.lock();
        unsafe {
            let playing = vlc_ffi::libvlc_media_player_is_playing(mp) != 0;
            vlc_ffi::libvlc_media_player_set_pause(mp, if playing { 1 } else { 0 });
            if !playing && vlc_ffi::libvlc_media_player_get_state(mp) != libvlc_state_t::Playing {
                let _ = vlc_ffi::libvlc_media_player_play(mp);
            }
        }
        Ok(())
    }

    pub fn seek(&self, seconds: f64) -> Result<()> {
        let mp = *self.mp.lock();
        let ms = (seconds.max(0.0) * 1000.0) as i64;
        unsafe { vlc_ffi::libvlc_media_player_set_time(mp, ms) };
        Ok(())
    }

    pub fn seek_relative(&self, delta: f64) -> Result<()> {
        let mp = *self.mp.lock();
        unsafe {
            let cur = vlc_ffi::libvlc_media_player_get_time(mp);
            if cur < 0 {
                return Ok(());
            }
            let next = (cur as f64 + delta * 1000.0).max(0.0) as i64;
            vlc_ffi::libvlc_media_player_set_time(mp, next);
        }
        Ok(())
    }

    pub fn set_volume(&self, vol: f64) -> Result<()> {
        let mp = *self.mp.lock();
        let v = vol.clamp(0.0, 200.0) as i32;
        unsafe {
            let _ = vlc_ffi::libvlc_audio_set_volume(mp, v);
        }
        Ok(())
    }

    pub fn set_mute(&self, mute: bool) -> Result<()> {
        let mp = *self.mp.lock();
        *self.muted.lock() = mute;
        unsafe { vlc_ffi::libvlc_audio_set_mute(mp, if mute { 1 } else { 0 }) };
        Ok(())
    }

    pub fn set_speed(&self, speed: f64) -> Result<()> {
        let mp = *self.mp.lock();
        unsafe {
            let _ = vlc_ffi::libvlc_media_player_set_rate(mp, speed.clamp(0.25, 4.0) as f32);
        }
        Ok(())
    }

    pub fn set_aid(&self, id: i64) -> Result<()> {
        let mp = *self.mp.lock();
        unsafe {
            let _ = vlc_ffi::libvlc_audio_set_track(mp, id as i32);
        }
        Ok(())
    }

    pub fn set_sid(&self, id: i64) -> Result<()> {
        let mp = *self.mp.lock();
        unsafe {
            let _ = vlc_ffi::libvlc_video_set_spu(mp, id as i32);
        }
        Ok(())
    }

    pub fn fullscreen(&self, on: bool) -> Result<()> {
        let mp = *self.mp.lock();
        unsafe { vlc_ffi::libvlc_set_fullscreen(mp, if on { 1 } else { 0 }) };
        Ok(())
    }

    pub fn stop(&self) {
        let mp = *self.mp.lock();
        unsafe { vlc_ffi::libvlc_media_player_stop(mp) };
        self.surface.hide();
    }

    pub fn stats(&self) -> Result<Value> {
        let mp = *self.mp.lock();
        unsafe {
            let state = vlc_ffi::libvlc_media_player_get_state(mp);
            let pause = !matches!(state, libvlc_state_t::Playing);
            let time_ms = vlc_ffi::libvlc_media_player_get_time(mp);
            let len_ms = vlc_ffi::libvlc_media_player_get_length(mp);
            let volume = vlc_ffi::libvlc_audio_get_volume(mp);
            let mute = vlc_ffi::libvlc_audio_get_mute(mp) != 0 || *self.muted.lock();
            let speed = vlc_ffi::libvlc_media_player_get_rate(mp);
            let mut w = 0u32;
            let mut h = 0u32;
            let _ = vlc_ffi::libvlc_video_get_size(mp, 0, &mut w, &mut h);
            let aid = vlc_ffi::libvlc_audio_get_track(mp);
            let sid = vlc_ffi::libvlc_video_get_spu(mp);
            let audio_tracks = track_list(vlc_ffi::libvlc_audio_get_track_description(mp));
            let spu_tracks = track_list(vlc_ffi::libvlc_video_get_spu_description(mp));
            Ok(json!({
                "pause": pause,
                "time_pos": if time_ms < 0 { Value::Null } else { json!(time_ms as f64 / 1000.0) },
                "duration": if len_ms < 0 { Value::Null } else { json!(len_ms as f64 / 1000.0) },
                "volume": volume,
                "mute": mute,
                "speed": speed,
                "video_codec": Value::Null,
                "width": if w == 0 { Value::Null } else { json!(w) },
                "height": if h == 0 { Value::Null } else { json!(h) },
                "dropped_frames": Value::Null,
                "buffer_secs": Value::Null,
                "aid": aid,
                "sid": sid,
                "audio_tracks": audio_tracks,
                "spu_tracks": spu_tracks,
                "hwdec": self.hwdec.lock().clone(),
                "state": format!("{state:?}"),
            }))
        }
    }
}

fn track_list(head: *mut vlc_ffi::libvlc_track_description_t) -> Value {
    let mut out = Vec::new();
    let mut p = head;
    unsafe {
        while !p.is_null() {
            let id = (*p).i_id;
            let name = if (*p).psz_name.is_null() {
                String::new()
            } else {
                CStr::from_ptr((*p).psz_name).to_string_lossy().into_owned()
            };
            out.push(json!({"id": id, "name": name}));
            p = (*p).p_next;
        }
        if !head.is_null() {
            vlc_ffi::libvlc_track_description_list_release(head);
        }
    }
    Value::Array(out)
}

fn normalize_hwdec(s: &str) -> String {
    match s {
        "auto-safe" | "auto" | "any" => "any".into(),
        "no" | "none" => "none".into(),
        "nvdec" => "nvdec".into(),
        "vaapi" => "vaapi".into(),
        "vdpau" => "vdpau".into(),
        "cuda" => "nvdec".into(),
        other => other.to_string(),
    }
}

impl Drop for VlcPlayer {
    fn drop(&mut self) {
        self.stop();
        self.surface.destroy();
        let mp = *self.mp.lock();
        if !mp.is_null() {
            unsafe { vlc_ffi::libvlc_media_player_release(mp) };
        }
        if !self.instance.is_null() {
            unsafe { vlc_ffi::libvlc_release(self.instance) };
        }
    }
}

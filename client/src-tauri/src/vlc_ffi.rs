//! Minimal libVLC 3.x FFI (system libvlc.so).

#![allow(non_camel_case_types, dead_code)]

use std::os::raw::{c_char, c_int, c_uint, c_void};

pub type VideoLockCb =
    unsafe extern "C" fn(*mut c_void, *mut *mut c_void) -> *mut c_void;
pub type VideoUnlockCb = unsafe extern "C" fn(*mut c_void, *mut c_void, *const *mut c_void);
pub type VideoDisplayCb = unsafe extern "C" fn(*mut c_void, *mut c_void);
pub type VideoFormatCb = unsafe extern "C" fn(
    *mut *mut c_void,
    *mut c_char,
    *mut c_uint,
    *mut c_uint,
    *mut c_uint,
    *mut c_uint,
) -> c_uint;
pub type VideoCleanupCb = unsafe extern "C" fn(*mut c_void);

pub type libvlc_instance_t = c_void;
pub type libvlc_media_t = c_void;
pub type libvlc_media_player_t = c_void;

#[repr(C)]
pub struct libvlc_track_description_t {
    pub i_id: c_int,
    pub psz_name: *const c_char,
    pub p_next: *mut libvlc_track_description_t,
}

#[repr(C)]
#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub enum libvlc_state_t {
    NothingSpecial = 0,
    Opening = 1,
    Buffering = 2,
    Playing = 3,
    Paused = 4,
    Stopped = 5,
    Ended = 6,
    Error = 7,
}

// Linked via build.rs (search path under .deps or pkg-config).
unsafe extern "C" {
    pub fn libvlc_new(argc: c_int, argv: *const *const c_char) -> *mut libvlc_instance_t;
    pub fn libvlc_release(p: *mut libvlc_instance_t);
    pub fn libvlc_errmsg() -> *const c_char;

    pub fn libvlc_media_new_location(
        inst: *mut libvlc_instance_t,
        psz_mrl: *const c_char,
    ) -> *mut libvlc_media_t;
    pub fn libvlc_media_add_option(media: *mut libvlc_media_t, psz: *const c_char);
    pub fn libvlc_media_release(media: *mut libvlc_media_t);

    pub fn libvlc_media_player_new(
        inst: *mut libvlc_instance_t,
    ) -> *mut libvlc_media_player_t;
    pub fn libvlc_media_player_new_from_media(
        media: *mut libvlc_media_t,
    ) -> *mut libvlc_media_player_t;
    pub fn libvlc_media_player_set_media(
        mp: *mut libvlc_media_player_t,
        media: *mut libvlc_media_t,
    );
    pub fn libvlc_media_player_release(mp: *mut libvlc_media_player_t);
    pub fn libvlc_media_player_play(mp: *mut libvlc_media_player_t) -> c_int;
    pub fn libvlc_media_player_stop(mp: *mut libvlc_media_player_t);
    pub fn libvlc_media_player_set_pause(mp: *mut libvlc_media_player_t, do_pause: c_int);
    pub fn libvlc_media_player_get_state(mp: *mut libvlc_media_player_t) -> libvlc_state_t;
    pub fn libvlc_media_player_is_playing(mp: *mut libvlc_media_player_t) -> c_int;
    pub fn libvlc_media_player_get_time(mp: *mut libvlc_media_player_t) -> i64;
    pub fn libvlc_media_player_set_time(mp: *mut libvlc_media_player_t, i_time: i64);
    pub fn libvlc_media_player_get_length(mp: *mut libvlc_media_player_t) -> i64;
    pub fn libvlc_media_player_set_rate(mp: *mut libvlc_media_player_t, rate: f32) -> c_int;
    pub fn libvlc_media_player_get_rate(mp: *mut libvlc_media_player_t) -> f32;
    pub fn libvlc_video_set_callbacks(
        mp: *mut libvlc_media_player_t,
        lock: Option<VideoLockCb>,
        unlock: Option<VideoUnlockCb>,
        display: Option<VideoDisplayCb>,
        opaque: *mut c_void,
    );
    pub fn libvlc_video_set_format_callbacks(
        mp: *mut libvlc_media_player_t,
        setup: Option<VideoFormatCb>,
        cleanup: Option<VideoCleanupCb>,
    );

    pub fn libvlc_video_get_size(
        mp: *mut libvlc_media_player_t,
        num: c_uint,
        px: *mut c_uint,
        py: *mut c_uint,
    ) -> c_int;
    pub fn libvlc_set_fullscreen(mp: *mut libvlc_media_player_t, b_fullscreen: c_int);
    pub fn libvlc_get_fullscreen(mp: *mut libvlc_media_player_t) -> c_int;
    pub fn libvlc_video_get_spu(mp: *mut libvlc_media_player_t) -> c_int;
    pub fn libvlc_video_set_spu(mp: *mut libvlc_media_player_t, i_spu: c_int) -> c_int;
    pub fn libvlc_video_get_spu_description(
        mp: *mut libvlc_media_player_t,
    ) -> *mut libvlc_track_description_t;

    pub fn libvlc_audio_get_volume(mp: *mut libvlc_media_player_t) -> c_int;
    pub fn libvlc_audio_set_volume(mp: *mut libvlc_media_player_t, vol: c_int) -> c_int;
    pub fn libvlc_audio_get_mute(mp: *mut libvlc_media_player_t) -> c_int;
    pub fn libvlc_audio_set_mute(mp: *mut libvlc_media_player_t, status: c_int);
    pub fn libvlc_audio_get_track(mp: *mut libvlc_media_player_t) -> c_int;
    pub fn libvlc_audio_set_track(mp: *mut libvlc_media_player_t, i_track: c_int) -> c_int;
    pub fn libvlc_audio_get_track_description(
        mp: *mut libvlc_media_player_t,
    ) -> *mut libvlc_track_description_t;

    pub fn libvlc_track_description_list_release(p: *mut libvlc_track_description_t);
}

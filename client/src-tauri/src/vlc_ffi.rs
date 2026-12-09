//! libVLC 4 symbols used by the desktop player.
//! Layout-sensitive structs match the headers installed under `.deps/usr/include`.

use std::os::raw::{c_char, c_int, c_void};

#[repr(C)]
pub struct libvlc_instance_t {
    _private: [u8; 0],
}
#[repr(C)]
pub struct libvlc_media_t {
    _private: [u8; 0],
}
#[repr(C)]
pub struct libvlc_media_player_t {
    _private: [u8; 0],
}
#[repr(C)]
pub struct libvlc_media_tracklist_t {
    _private: [u8; 0],
}
#[repr(C)]
pub struct libvlc_media_track_t {
    pub i_codec: u32,
    pub i_original_fourcc: u32,
    pub i_id: c_int,
    pub i_type: c_int,
    pub i_profile: c_int,
    pub i_level: c_int,
    pub _u: *mut c_void,
    pub i_bitrate: u32,
    pub _pad: u32,
    pub psz_language: *mut c_char,
    pub psz_description: *mut c_char,
    pub psz_id: *const c_char,
    pub id_stable: bool,
    pub _pad2: [u8; 7],
    pub psz_name: *mut c_char,
    pub selected: bool,
}

pub const TRACK_AUDIO: c_int = 0;
pub const TRACK_TEXT: c_int = 2;

pub const ENGINE_OPENGL: c_int = 1;
pub const ENGINE_GLES2: c_int = 2;

#[repr(C)]
pub struct libvlc_video_render_cfg_t {
    pub width: u32,
    pub height: u32,
    pub bitdepth: u32,
    pub full_range: bool,
    pub _pad: [u8; 3],
    pub colorspace: c_int,
    pub primaries: c_int,
    pub transfer: c_int,
    pub _pad2: [u8; 4],
    pub device: *mut c_void,
}

#[repr(C)]
pub struct libvlc_video_output_cfg_t {
    pub opengl_format: c_int,
    pub _union_rest: [u8; 12],
    pub full_range: u8,
    pub _pad: [u8; 3],
    pub colorspace: c_int,
    pub primaries: c_int,
    pub transfer: c_int,
    pub orientation: c_int,
}

pub type ResizeCb = unsafe extern "C" fn(*mut c_void, u32, u32);
pub type MouseMoveCb = unsafe extern "C" fn(*mut c_void, c_int, c_int);
pub type MouseButtonCb = unsafe extern "C" fn(*mut c_void, c_int);

pub type SetupCb =
    unsafe extern "C" fn(*mut *mut c_void, *const c_void, *mut c_void) -> bool;
pub type CleanupCb = unsafe extern "C" fn(*mut c_void);
pub type SetWindowCb = unsafe extern "C" fn(
    *mut c_void,
    Option<ResizeCb>,
    Option<MouseMoveCb>,
    Option<MouseButtonCb>,
    Option<MouseButtonCb>,
    *mut c_void,
);
pub type UpdateOutputCb = unsafe extern "C" fn(
    *mut c_void,
    *const libvlc_video_render_cfg_t,
    *mut libvlc_video_output_cfg_t,
) -> bool;
pub type SwapCb = unsafe extern "C" fn(*mut c_void);
pub type MakeCurrentCb = unsafe extern "C" fn(*mut c_void, bool) -> bool;
pub type GetProcCb = unsafe extern "C" fn(*mut c_void, *const c_char) -> *mut c_void;

#[link(name = "vlc")]
unsafe extern "C" {
    pub fn libvlc_new(argc: c_int, argv: *const *const c_char) -> *mut libvlc_instance_t;
    pub fn libvlc_release(instance: *mut libvlc_instance_t);
    pub fn libvlc_errmsg() -> *const c_char;

    pub fn libvlc_media_new_location(mrl: *const c_char) -> *mut libvlc_media_t;
    pub fn libvlc_media_add_option(media: *mut libvlc_media_t, options: *const c_char);
    pub fn libvlc_media_release(media: *mut libvlc_media_t);

    pub fn libvlc_media_player_new(
        instance: *mut libvlc_instance_t,
        cbs: *const c_void,
        opaque: *mut c_void,
    ) -> *mut libvlc_media_player_t;
    pub fn libvlc_media_player_release(mp: *mut libvlc_media_player_t);
    pub fn libvlc_media_player_set_media(mp: *mut libvlc_media_player_t, media: *mut libvlc_media_t);
    pub fn libvlc_media_player_play(mp: *mut libvlc_media_player_t) -> c_int;
    pub fn libvlc_media_player_set_pause(mp: *mut libvlc_media_player_t, do_pause: c_int);
    pub fn libvlc_media_player_is_playing(mp: *mut libvlc_media_player_t) -> bool;
    pub fn libvlc_media_player_stop_async(mp: *mut libvlc_media_player_t) -> c_int;
    pub fn libvlc_media_player_get_time(mp: *mut libvlc_media_player_t) -> i64;
    pub fn libvlc_media_player_set_time(mp: *mut libvlc_media_player_t, time: i64, fast: bool) -> c_int;
    pub fn libvlc_media_player_get_length(mp: *mut libvlc_media_player_t) -> i64;
    pub fn libvlc_media_player_get_rate(mp: *mut libvlc_media_player_t) -> f32;
    pub fn libvlc_media_player_set_rate(mp: *mut libvlc_media_player_t, rate: f32) -> c_int;
    pub fn libvlc_media_player_get_state(mp: *mut libvlc_media_player_t) -> c_int;

    pub fn libvlc_audio_set_volume(mp: *mut libvlc_media_player_t, volume: c_int) -> c_int;
    pub fn libvlc_audio_get_volume(mp: *mut libvlc_media_player_t) -> c_int;
    pub fn libvlc_audio_set_mute(mp: *mut libvlc_media_player_t, status: c_int);
    pub fn libvlc_audio_get_mute(mp: *mut libvlc_media_player_t) -> c_int;

    pub fn libvlc_video_get_size(
        mp: *mut libvlc_media_player_t,
        num: u32,
        px: *mut u32,
        py: *mut u32,
    ) -> c_int;

    pub fn libvlc_video_set_output_callbacks(
        mp: *mut libvlc_media_player_t,
        engine: c_int,
        setup: SetupCb,
        cleanup: CleanupCb,
        window: SetWindowCb,
        update: UpdateOutputCb,
        swap: SwapCb,
        make_current: MakeCurrentCb,
        get_proc: GetProcCb,
        metadata: *const c_void,
        select_plane: *const c_void,
        opaque: *mut c_void,
    ) -> bool;

    pub fn libvlc_media_player_get_tracklist(
        mp: *mut libvlc_media_player_t,
        type_: c_int,
        selected: bool,
    ) -> *mut libvlc_media_tracklist_t;
    pub fn libvlc_media_tracklist_count(list: *const libvlc_media_tracklist_t) -> usize;
    pub fn libvlc_media_tracklist_at(
        list: *mut libvlc_media_tracklist_t,
        index: usize,
    ) -> *mut libvlc_media_track_t;
    pub fn libvlc_media_tracklist_delete(list: *mut libvlc_media_tracklist_t);
    pub fn libvlc_media_player_select_track(
        mp: *mut libvlc_media_player_t,
        track: *const libvlc_media_track_t,
    );
    pub fn libvlc_media_player_unselect_track_type(mp: *mut libvlc_media_player_t, type_: c_int);
}

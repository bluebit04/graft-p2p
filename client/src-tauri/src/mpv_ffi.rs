//! Minimal libmpv FFI (client API + OpenGL render API).
//!
//! Linked against the system `libmpv.so` (see `build.rs`).

#![allow(non_camel_case_types, dead_code)]

use std::os::raw::{c_char, c_int, c_void};

pub type mpv_handle = c_void;
pub type mpv_render_context = c_void;

pub const MPV_RENDER_API_TYPE_OPENGL: &str = "opengl";
pub const MPV_RENDER_PARAM_API_TYPE: u32 = 1;
pub const MPV_RENDER_PARAM_OPENGL_INIT_PARAMS: u32 = 2;
pub const MPV_RENDER_PARAM_OPENGL_FBO: u32 = 3;
pub const MPV_RENDER_PARAM_FLIP_Y: u32 = 4;
pub const MPV_RENDER_PARAM_INVALID: u32 = 0;

pub const MPV_FORMAT_STRING: u32 = 1;
pub const MPV_FORMAT_FLAG: u32 = 3;
pub const MPV_FORMAT_INT64: u32 = 4;
pub const MPV_FORMAT_DOUBLE: u32 = 5;

#[repr(C)]
pub struct mpv_opengl_init_params {
    pub get_proc_address: Option<
        unsafe extern "C" fn(ctx: *mut c_void, name: *const c_char) -> *mut c_void,
    >,
    pub get_proc_address_ctx: *mut c_void,
}

#[repr(C)]
pub struct mpv_opengl_fbo {
    pub fbo: c_int,
    pub w: c_int,
    pub h: c_int,
    pub internal_format: c_int,
}

#[repr(C)]
pub struct mpv_render_param {
    pub type_: u32,
    pub data: *mut c_void,
}

unsafe extern "C" {
    pub fn mpv_create() -> *mut mpv_handle;
    pub fn mpv_initialize(ctx: *mut mpv_handle) -> c_int;
    pub fn mpv_destroy(ctx: *mut mpv_handle);
    pub fn mpv_terminate_destroy(ctx: *mut mpv_handle);

    pub fn mpv_set_option_string(
        ctx: *mut mpv_handle,
        name: *const c_char,
        data: *const c_char,
    ) -> c_int;
    pub fn mpv_set_property_string(
        ctx: *mut mpv_handle,
        name: *const c_char,
        data: *const c_char,
    ) -> c_int;
    pub fn mpv_get_property(
        ctx: *mut mpv_handle,
        name: *const c_char,
        format: u32,
        data: *mut c_void,
    ) -> c_int;
    pub fn mpv_set_property(
        ctx: *mut mpv_handle,
        name: *const c_char,
        format: u32,
        data: *mut c_void,
    ) -> c_int;
    pub fn mpv_command(ctx: *mut mpv_handle, args: *const *const c_char) -> c_int;
    pub fn mpv_command_string(ctx: *mut mpv_handle, args: *const c_char) -> c_int;
    pub fn mpv_error_string(error: c_int) -> *const c_char;
    pub fn mpv_free(data: *mut c_void);

    pub fn mpv_render_context_create(
        res: *mut *mut mpv_render_context,
        mpv: *mut mpv_handle,
        params: *mut mpv_render_param,
    ) -> c_int;
    pub fn mpv_render_context_render(
        ctx: *mut mpv_render_context,
        params: *mut mpv_render_param,
    ) -> c_int;
    pub fn mpv_render_context_free(ctx: *mut mpv_render_context);
    pub fn mpv_render_context_update(ctx: *mut mpv_render_context) -> u64;
}

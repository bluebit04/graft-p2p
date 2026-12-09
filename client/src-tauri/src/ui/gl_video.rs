//! GtkGLArea fed by libVLC 4's OpenGL host callbacks.
//!
//! The framebuffer objects live only on the sibling context VLC draws with.
//! The widget context samples the shared texture ids. Three textures rotate
//! so the widget never samples the texture VLC is writing.

use std::ffi::CStr;
use std::os::raw::{c_char, c_int, c_void};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{bail, Result};
use gtk::glib;
use gtk::prelude::*;
use parking_lot::{Condvar, Mutex};
use tracing::{error, info, warn};

use crate::vlc_ffi::{self, libvlc_media_player_t};

const GL_TEXTURE_2D: u32 = 0x0DE1;
const GL_RGBA: u32 = 0x1908;
const GL_UNSIGNED_BYTE: u32 = 0x1401;
const GL_FRAMEBUFFER: u32 = 0x8D40;
const GL_COLOR_ATTACHMENT0: u32 = 0x8CE0;
const GL_TRIANGLE_STRIP: u32 = 0x0005;
const GL_ARRAY_BUFFER: u32 = 0x8892;
const GL_STATIC_DRAW: u32 = 0x88E4;
const GL_FLOAT: u32 = 0x1406;
const GL_COLOR_BUFFER_BIT: u32 = 0x00004000;
const GL_TEXTURE0: u32 = 0x84C0;
const GL_VERTEX_SHADER: u32 = 0x8B31;
const GL_FRAGMENT_SHADER: u32 = 0x8B30;
const GL_COMPILE_STATUS: u32 = 0x8B81;
const GL_LINK_STATUS: u32 = 0x8B82;
const GL_TEXTURE_MIN_FILTER: u32 = 0x2801;
const GL_TEXTURE_MAG_FILTER: u32 = 0x2800;
const GL_TEXTURE_WRAP_S: u32 = 0x2802;
const GL_TEXTURE_WRAP_T: u32 = 0x2803;
const GL_LINEAR: u32 = 0x2601;
const GL_CLAMP_TO_EDGE: u32 = 0x812F;
const GL_SYNC_GPU_COMMANDS_COMPLETE: u32 = 0x9117;

const EGL_CONFIG_ID: i32 = 0x3028;
const EGL_NONE: i32 = 0x3038;
const EGL_EXTENSIONS: i32 = 0x3055;
const EGL_HEIGHT: i32 = 0x3056;
const EGL_WIDTH: i32 = 0x3057;
const EGL_DRAW: i32 = 0x3059;
const EGL_READ: i32 = 0x305A;
const EGL_CONTEXT_CLIENT_TYPE: i32 = 0x3097;
const EGL_CONTEXT_CLIENT_VERSION: i32 = 0x3098;
const EGL_OPENGL_ES_API: i32 = 0x30A0;
const EGL_OPENGL_API: i32 = 0x30A2;

const BT709_SPACE: c_int = 2;
const BT709_PRIMARIES: c_int = 3;
const SRGB_TRANSFER: c_int = 2;

type GetProcFn = unsafe extern "C" fn(*const c_char) -> *mut c_void;

#[derive(Clone, Copy)]
struct GlFns {
    gen_textures: unsafe extern "C" fn(c_int, *mut u32),
    bind_texture: unsafe extern "C" fn(u32, u32),
    tex_image_2d: unsafe extern "C" fn(u32, c_int, c_int, i32, i32, c_int, u32, u32, *const c_void),
    tex_parameteri: unsafe extern "C" fn(u32, u32, c_int),
    gen_framebuffers: unsafe extern "C" fn(c_int, *mut u32),
    bind_framebuffer: unsafe extern "C" fn(u32, u32),
    framebuffer_texture_2d: unsafe extern "C" fn(u32, u32, u32, u32, c_int),
    flush: unsafe extern "C" fn(),
    fence_sync: unsafe extern "C" fn(u32, u32) -> *mut c_void,
    delete_sync: unsafe extern "C" fn(*mut c_void),
    wait_sync: unsafe extern "C" fn(*mut c_void, u32, u64),
    clear: unsafe extern "C" fn(u32),
    clear_color: unsafe extern "C" fn(f32, f32, f32, f32),
    use_program: unsafe extern "C" fn(u32),
    uniform1i: unsafe extern "C" fn(c_int, c_int),
    uniform1f: unsafe extern "C" fn(c_int, f32),
    gen_vertex_arrays: unsafe extern "C" fn(c_int, *mut u32),
    bind_vertex_array: unsafe extern "C" fn(u32),
    gen_buffers: unsafe extern "C" fn(c_int, *mut u32),
    bind_buffer: unsafe extern "C" fn(u32, u32),
    buffer_data: unsafe extern "C" fn(u32, isize, *const c_void, u32),
    enable_vertex_attrib: unsafe extern "C" fn(u32),
    vertex_attrib_pointer: unsafe extern "C" fn(u32, c_int, u32, u8, i32, *const c_void),
    draw_arrays: unsafe extern "C" fn(u32, c_int, i32),
    active_texture: unsafe extern "C" fn(u32),
    create_shader: unsafe extern "C" fn(u32) -> u32,
    shader_source: unsafe extern "C" fn(u32, i32, *const *const c_char, *const c_int),
    compile_shader: unsafe extern "C" fn(u32),
    get_shader_iv: unsafe extern "C" fn(u32, u32, *mut c_int),
    get_shader_info_log: unsafe extern "C" fn(u32, i32, *mut i32, *mut c_char),
    create_program: unsafe extern "C" fn() -> u32,
    attach_shader: unsafe extern "C" fn(u32, u32),
    link_program: unsafe extern "C" fn(u32),
    bind_attrib_location: unsafe extern "C" fn(u32, u32, *const c_char),
    get_program_iv: unsafe extern "C" fn(u32, u32, *mut c_int),
    get_program_info_log: unsafe extern "C" fn(u32, i32, *mut i32, *mut c_char),
    get_uniform_location: unsafe extern "C" fn(u32, *const c_char) -> c_int,
}

#[derive(Clone, Copy)]
struct EglSibling {
    dpy: *mut c_void,
    ctx: *mut c_void,
    surface: *mut c_void,
    make_current: unsafe extern "C" fn(*mut c_void, *mut c_void, *mut c_void, *mut c_void) -> u32,
    get_proc: GetProcFn,
}

#[derive(Clone, Copy)]
struct GlxSibling {
    dpy: *mut c_void,
    ctx: *mut c_void,
    drawable: u64,
    make_current: unsafe extern "C" fn(*mut c_void, u64, *mut c_void) -> i32,
    get_proc: GetProcFn,
}

enum CurrentApi {
    Egl(EglSibling),
    Glx(GlxSibling),
}

struct Gpu {
    api: Option<CurrentApi>,
    gl: Option<GlFns>,
    textures: [u32; 3],
    fbos: [u32; 3],
    fences: [*mut c_void; 3],
    retire: Vec<*mut c_void>,
    bound_slot: Option<usize>,
    idx_render: usize,
    idx_swap: usize,
    idx_display: usize,
    updated: bool,
    width: u32,
    height: u32,
    program: u32,
    vao: u32,
    tex_loc: c_int,
    flip_loc: c_int,
    flip_v: bool,
}

struct Ready {
    done: bool,
    ok: bool,
    es: bool,
}

struct Report {
    resize: Option<vlc_ffi::ResizeCb>,
    opaque: *mut c_void,
    width: u32,
    height: u32,
}

struct Inner {
    area: gtk::GLArea,
    widget_ptr: usize,
    gpu: Mutex<Gpu>,
    ready: Mutex<Ready>,
    ready_cv: Condvar,
    report: Mutex<Report>,
    swaps: AtomicU64,
    draws: AtomicU64,
    output_set: AtomicBool,
}

unsafe impl Send for Gpu {}
unsafe impl Sync for Gpu {}
unsafe impl Send for Report {}
unsafe impl Sync for Report {}

pub struct GlVideo {
    inner: Arc<Inner>,
}

impl GlVideo {
    pub fn new() -> Self {
        let area = gtk::GLArea::new();
        area.set_use_es(false);
        area.set_required_version(3, 2);
        area.set_has_depth_buffer(false);
        area.set_has_stencil_buffer(false);
        area.set_auto_render(true);
        area.set_can_focus(false);
        area.set_hexpand(true);
        area.set_vexpand(true);
        area.set_size_request(640, 360);

        let inner = Arc::new(Inner {
            widget_ptr: area.as_ptr() as usize,
            area: area.clone(),
            gpu: Mutex::new(Gpu {
                api: None,
                gl: None,
                textures: [0; 3],
                fbos: [0; 3],
                fences: [std::ptr::null_mut(); 3],
                retire: Vec::new(),
                bound_slot: None,
                idx_render: 0,
                idx_swap: 1,
                idx_display: 2,
                updated: false,
                width: 0,
                height: 0,
                program: 0,
                vao: 0,
                tex_loc: -1,
                flip_loc: -1,
                flip_v: false,
            }),
            ready: Mutex::new(Ready {
                done: false,
                ok: false,
                es: false,
            }),
            ready_cv: Condvar::new(),
            report: Mutex::new(Report {
                resize: None,
                opaque: std::ptr::null_mut(),
                width: 0,
                height: 0,
            }),
            swaps: AtomicU64::new(0),
            draws: AtomicU64::new(0),
            output_set: AtomicBool::new(false),
        });

        let realize_inner = Arc::clone(&inner);
        area.connect_realize(move |area| realize(area, &realize_inner));

        let render_inner = Arc::clone(&inner);
        area.connect_render(move |_area, _ctx| {
            draw(&render_inner);
            glib::Propagation::Stop
        });

        let size_inner = Arc::clone(&inner);
        area.connect_size_allocate(move |widget, alloc| {
            let scale = widget.scale_factor().max(1) as u32;
            let width = (alloc.width().max(0) as u32).saturating_mul(scale);
            let height = (alloc.height().max(0) as u32).saturating_mul(scale);
            report_size(&size_inner, width, height);
        });

        Self { inner }
    }

    pub fn widget(&self) -> &gtk::GLArea {
        &self.inner.area
    }

    pub fn swap_count(&self) -> u64 {
        self.inner.swaps.load(Ordering::Relaxed)
    }

    pub fn set_flip_v(&self, flip: bool) {
        self.inner.gpu.lock().flip_v = flip;
        self.inner.area.queue_render();
    }

    pub fn set_window_fullscreen(&self, on: bool) {
        let Some(top) = self.inner.area.toplevel() else {
            return;
        };
        let Ok(window) = top.downcast::<gtk::Window>() else {
            return;
        };
        if on {
            window.fullscreen();
        } else {
            window.unfullscreen();
        }
    }

    pub fn install(&self, mp: *mut libvlc_media_player_t) -> Result<()> {
        if self.inner.output_set.swap(true, Ordering::SeqCst) {
            return Ok(());
        }
        let (ok, es) = {
            let ready = self.inner.ready.lock();
            if !ready.done {
                bail!("video widget is not realized");
            }
            (ready.ok, ready.es)
        };
        if !ok {
            self.inner.output_set.store(false, Ordering::SeqCst);
            bail!("OpenGL sibling context was not created");
        }
        let engine = if es {
            vlc_ffi::ENGINE_GLES2
        } else {
            vlc_ffi::ENGINE_OPENGL
        };
        let opaque = Arc::as_ptr(&self.inner) as *mut c_void;
        let accepted = unsafe {
            vlc_ffi::libvlc_video_set_output_callbacks(
                mp,
                engine,
                setup_cb,
                cleanup_cb,
                set_window_cb,
                update_output_cb,
                swap_cb,
                make_current_cb,
                get_proc_cb,
                std::ptr::null(),
                std::ptr::null(),
                opaque,
            )
        };
        if !accepted {
            self.inner.output_set.store(false, Ordering::SeqCst);
            bail!("libvlc rejected the OpenGL output callbacks");
        }
        info!(es, "libVLC OpenGL output callbacks installed");
        Ok(())
    }
}

fn realize(area: &gtk::GLArea, inner: &Arc<Inner>) {
    area.make_current();
    if let Some(err) = area.error() {
        error!("GtkGLArea has no context: {err}");
        finish_ready(inner, false, false);
        return;
    }
    match create_sibling() {
        Ok((api, es)) => {
            {
                let mut gpu = inner.gpu.lock();
                gpu.api = Some(api);
                if !enter_sibling(&gpu) {
                    error!("could not make the VLC sibling context current");
                    finish_ready(inner, false, es);
                    return;
                }
                let procs = proc_from(&gpu);
                let gl = match load_gl(procs) {
                    Some(gl) => gl,
                    None => {
                        error!("OpenGL entry points were not found");
                        leave_sibling(&gpu);
                        finish_ready(inner, false, es);
                        return;
                    }
                };
                let mut textures = [0u32; 3];
                unsafe { (gl.gen_textures)(3, textures.as_mut_ptr()) };
                for tex in textures {
                    unsafe {
                        (gl.bind_texture)(GL_TEXTURE_2D, tex);
                        (gl.tex_parameteri)(GL_TEXTURE_2D, GL_TEXTURE_MIN_FILTER, GL_LINEAR as c_int);
                        (gl.tex_parameteri)(GL_TEXTURE_2D, GL_TEXTURE_MAG_FILTER, GL_LINEAR as c_int);
                        (gl.tex_parameteri)(GL_TEXTURE_2D, GL_TEXTURE_WRAP_S, GL_CLAMP_TO_EDGE as c_int);
                        (gl.tex_parameteri)(GL_TEXTURE_2D, GL_TEXTURE_WRAP_T, GL_CLAMP_TO_EDGE as c_int);
                        (gl.tex_image_2d)(
                            GL_TEXTURE_2D,
                            0,
                            GL_RGBA as c_int,
                            1,
                            1,
                            0,
                            GL_RGBA,
                            GL_UNSIGNED_BYTE,
                            std::ptr::null(),
                        );
                    }
                }
                unsafe { (gl.bind_texture)(GL_TEXTURE_2D, 0) };
                gpu.gl = Some(gl);
                gpu.textures = textures;
                leave_sibling(&gpu);
            }
            area.make_current();
            let program = {
                let gpu = inner.gpu.lock();
                let gl = gpu.gl.unwrap();
                build_program(gl, es)
            };
            if let Some((program, vao, tex_loc, flip_loc)) = program {
                let mut gpu = inner.gpu.lock();
                gpu.program = program;
                gpu.vao = vao;
                gpu.tex_loc = tex_loc;
                gpu.flip_loc = flip_loc;
            } else {
                error!("video shader failed to link");
                finish_ready(inner, false, es);
                return;
            }
            info!(es, "sibling OpenGL context is ready");
            finish_ready(inner, true, es);
        }
        Err(err) => {
            error!("sibling context: {err:#}");
            finish_ready(inner, false, false);
        }
    }
}

fn finish_ready(inner: &Inner, ok: bool, es: bool) {
    let mut ready = inner.ready.lock();
    ready.done = true;
    ready.ok = ok;
    ready.es = es;
    inner.ready_cv.notify_all();
}

fn report_size(inner: &Inner, width: u32, height: u32) {
    if width == 0 || height == 0 {
        return;
    }
    let report = inner.report.lock();
    let cb = report.resize;
    let opaque = report.opaque;
    drop(report);
    {
        let mut report = inner.report.lock();
        report.width = width;
        report.height = height;
    }
    if let Some(cb) = cb {
        unsafe { cb(opaque, width, height) };
    }
}

fn draw(inner: &Inner) {
    let mut gpu = inner.gpu.lock();
    let Some(gl) = gpu.gl else {
        return;
    };
    if gpu.updated {
        let next = gpu.idx_swap;
        gpu.idx_swap = gpu.idx_display;
        gpu.idx_display = next;
        gpu.updated = false;
    }
    let presented = inner.swaps.load(Ordering::Relaxed) > 0;
    let tex = gpu.textures[gpu.idx_display];
    let fence = gpu.fences[gpu.idx_display];
    let program = gpu.program;
    let vao = gpu.vao;
    let tex_loc = gpu.tex_loc;
    let flip_loc = gpu.flip_loc;
    let flip = gpu.flip_v;
    drop(gpu);

    unsafe {
        if !fence.is_null() {
            (gl.wait_sync)(fence, 0, u64::MAX);
        }
        (gl.clear_color)(0.0, 0.0, 0.0, 1.0);
        (gl.clear)(GL_COLOR_BUFFER_BIT);
        if presented && tex != 0 && program != 0 {
            (gl.use_program)(program);
            if tex_loc >= 0 {
                (gl.uniform1i)(tex_loc, 0);
            }
            if flip_loc >= 0 {
                (gl.uniform1f)(flip_loc, if flip { 1.0 } else { 0.0 });
            }
            (gl.active_texture)(GL_TEXTURE0);
            (gl.bind_texture)(GL_TEXTURE_2D, tex);
            if vao != 0 {
                (gl.bind_vertex_array)(vao);
            }
            (gl.draw_arrays)(GL_TRIANGLE_STRIP, 0, 4);
            inner.draws.fetch_add(1, Ordering::Relaxed);
        }
    }
}

fn reap_fences(gpu: &mut Gpu) {
    let Some(gl) = gpu.gl else {
        return;
    };
    let live = gpu.fences;
    let old = std::mem::take(&mut gpu.retire);
    for sync in old {
        if sync.is_null() || live.contains(&sync) {
            continue;
        }
        unsafe { (gl.delete_sync)(sync) };
    }
}

fn enter_sibling(gpu: &Gpu) -> bool {
    match gpu.api {
        Some(CurrentApi::Egl(api)) => unsafe {
            (api.make_current)(api.dpy, api.surface, api.surface, api.ctx) != 0
        },
        Some(CurrentApi::Glx(api)) => unsafe {
            (api.make_current)(api.dpy, api.drawable, api.ctx) != 0
        },
        None => false,
    }
}

fn leave_sibling(gpu: &Gpu) {
    match gpu.api {
        Some(CurrentApi::Egl(api)) => unsafe {
            (api.make_current)(api.dpy, std::ptr::null_mut(), std::ptr::null_mut(), std::ptr::null_mut());
        },
        Some(CurrentApi::Glx(api)) => unsafe {
            (api.make_current)(api.dpy, 0, std::ptr::null_mut());
        },
        None => {}
    }
}

fn proc_from(gpu: &Gpu) -> Option<GetProcFn> {
    match gpu.api {
        Some(CurrentApi::Egl(api)) => Some(api.get_proc),
        Some(CurrentApi::Glx(api)) => Some(api.get_proc),
        None => None,
    }
}

fn create_sibling() -> Result<(CurrentApi, bool)> {
    if let Some(api) = create_egl()? {
        let es = api.1;
        return Ok((CurrentApi::Egl(api.0), es));
    }
    if let Some(api) = create_glx()? {
        return Ok((CurrentApi::Glx(api), false));
    }
    bail!("no current EGL or GLX context on the widget");
}

fn create_egl() -> Result<Option<(EglSibling, bool)>> {
    let Some(lib) = dlopen(c"libEGL.so.1") else {
        return Ok(None);
    };
    let get_current_display: unsafe extern "C" fn() -> *mut c_void = load_sym(lib, c"eglGetCurrentDisplay")?;
    let get_current_context: unsafe extern "C" fn() -> *mut c_void = load_sym(lib, c"eglGetCurrentContext")?;
    let dpy = unsafe { get_current_display() };
    let current = unsafe { get_current_context() };
    if dpy.is_null() || current.is_null() {
        return Ok(None);
    }
    let query_context: unsafe extern "C" fn(*mut c_void, *mut c_void, i32, *mut i32) -> u32 =
        load_sym(lib, c"eglQueryContext")?;
    let choose_config: unsafe extern "C" fn(*mut c_void, *const i32, *mut *mut c_void, i32, *mut i32) -> u32 =
        load_sym(lib, c"eglChooseConfig")?;
    let bind_api: unsafe extern "C" fn(u32) -> u32 = load_sym(lib, c"eglBindAPI")?;
    let create_context: unsafe extern "C" fn(*mut c_void, *mut c_void, *mut c_void, *const i32) -> *mut c_void =
        load_sym(lib, c"eglCreateContext")?;
    let query_string: unsafe extern "C" fn(*mut c_void, i32) -> *const c_char = load_sym(lib, c"eglQueryString")?;
    let create_pbuffer: unsafe extern "C" fn(*mut c_void, *mut c_void, *const i32) -> *mut c_void =
        load_sym(lib, c"eglCreatePbufferSurface")?;
    let make_current: unsafe extern "C" fn(*mut c_void, *mut c_void, *mut c_void, *mut c_void) -> u32 =
        load_sym(lib, c"eglMakeCurrent")?;
    let get_proc: GetProcFn = load_sym(lib, c"eglGetProcAddress")?;
    let get_current_surface: unsafe extern "C" fn(i32) -> *mut c_void = load_sym(lib, c"eglGetCurrentSurface")?;

    let mut config_id = 0i32;
    let mut client = 0i32;
    unsafe {
        if query_context(dpy, current, EGL_CONFIG_ID, &mut config_id) == 0 {
            bail!("eglQueryContext(EGL_CONFIG_ID) failed");
        }
        if query_context(dpy, current, EGL_CONTEXT_CLIENT_TYPE, &mut client) == 0 {
            bail!("eglQueryContext(EGL_CONTEXT_CLIENT_TYPE) failed");
        }
    }
    let es = client == EGL_OPENGL_ES_API;
    let attribs = [EGL_CONFIG_ID, config_id, EGL_NONE];
    let mut config: *mut c_void = std::ptr::null_mut();
    let mut n = 0i32;
    unsafe {
        if choose_config(dpy, attribs.as_ptr(), &mut config, 1, &mut n) == 0 || config.is_null() {
            bail!("eglChooseConfig for EGL_CONFIG_ID {config_id} failed");
        }
        let api = if es { EGL_OPENGL_ES_API } else { EGL_OPENGL_API };
        if bind_api(api as u32) == 0 {
            bail!("eglBindAPI failed");
        }
    }
    let ctx_attribs = if es {
        vec![EGL_CONTEXT_CLIENT_VERSION, 2, EGL_NONE]
    } else {
        vec![EGL_NONE]
    };
    let sibling = unsafe { create_context(dpy, config, current, ctx_attribs.as_ptr()) };
    if sibling.is_null() {
        bail!("eglCreateContext failed");
    }
    let extensions = unsafe { query_string(dpy, EGL_EXTENSIONS) };
    let ext = if extensions.is_null() {
        String::new()
    } else {
        unsafe { CStr::from_ptr(extensions) }.to_string_lossy().into_owned()
    };
    let surfaceless = ext.contains("EGL_KHR_surfaceless_context");
    let surface = if surfaceless {
        std::ptr::null_mut()
    } else {
        let pb = [EGL_WIDTH, 1, EGL_HEIGHT, 1, EGL_NONE];
        let surface = unsafe { create_pbuffer(dpy, config, pb.as_ptr()) };
        if surface.is_null() {
            bail!("EGL has no surfaceless context and the 1x1 pbuffer failed");
        }
        surface
    };
    let gtk_draw = unsafe { get_current_surface(EGL_DRAW) };
    let gtk_read = unsafe { get_current_surface(EGL_READ) };
    info!(es, surfaceless, config_id, "EGL sibling context created");
    let api = EglSibling {
        dpy,
        ctx: sibling,
        surface,
        make_current,
        get_proc,
    };
    if unsafe { make_current(dpy, surface, surface, sibling) } == 0 {
        bail!("eglMakeCurrent(sibling) failed");
    }
    unsafe {
        make_current(dpy, gtk_draw, gtk_read, current);
    }
    Ok(Some((api, es)))
}

fn create_glx() -> Result<Option<GlxSibling>> {
    let Some(lib) = dlopen(c"libGL.so.1") else {
        return Ok(None);
    };
    let get_display: unsafe extern "C" fn() -> *mut c_void = load_sym(lib, c"glXGetCurrentDisplay")?;
    let get_context: unsafe extern "C" fn() -> *mut c_void = load_sym(lib, c"glXGetCurrentContext")?;
    let get_drawable: unsafe extern "C" fn() -> u64 = load_sym(lib, c"glXGetCurrentDrawable")?;
    let dpy = unsafe { get_display() };
    let current = unsafe { get_context() };
    if dpy.is_null() || current.is_null() {
        return Ok(None);
    }
    let query: unsafe extern "C" fn(*mut c_void, *mut c_void, c_int, *mut c_int) -> c_int =
        load_sym(lib, c"glXQueryContext")?;
    let choose: unsafe extern "C" fn(*mut c_void, c_int, *const c_int, *mut c_int) -> *mut *mut c_void =
        load_sym(lib, c"glXChooseFBConfig")?;
    let create_new: unsafe extern "C" fn(*mut c_void, *mut c_void, c_int, *mut c_void, c_int) -> *mut c_void =
        load_sym(lib, c"glXCreateNewContext")?;
    let create_pbuffer: unsafe extern "C" fn(*mut c_void, *mut c_void, *const c_int) -> u64 =
        load_sym(lib, c"glXCreatePbuffer")?;
    let make_current: unsafe extern "C" fn(*mut c_void, u64, *mut c_void) -> i32 =
        load_sym(lib, c"glXMakeCurrent")?;
    let get_proc: GetProcFn = load_sym(lib, c"glXGetProcAddressARB")?;
    let x11 = dlopen(c"libX11.so.6").ok_or_else(|| anyhow::anyhow!("libX11.so.6 missing"))?;
    let default_screen: unsafe extern "C" fn(*mut c_void) -> c_int = load_sym(x11, c"XDefaultScreen")?;
    let xfree: unsafe extern "C" fn(*mut c_void) = load_sym(x11, c"XFree")?;

    let mut config_id = 0i32;
    unsafe {
        if query(dpy, current, 0x8013, &mut config_id) != 0 {
            bail!("glXQueryContext(GLX_FBCONFIG_ID) failed");
        }
    }
    let screen = unsafe { default_screen(dpy) };
    let attribs = [0x8013, config_id, 0];
    let mut n = 0i32;
    let list = unsafe { choose(dpy, screen, attribs.as_ptr(), &mut n) };
    if list.is_null() || n < 1 {
        bail!("glXChooseFBConfig found no match for config {config_id}");
    }
    let config = unsafe { *list };
    unsafe { xfree(list as *mut c_void) };
    let sibling = unsafe { create_new(dpy, config, 0x8014, current, 1) };
    if sibling.is_null() {
        bail!("glXCreateNewContext failed");
    }
    let pb_attribs = [0x8041, 1, 0x8042, 1, 0];
    let pbuffer = unsafe { create_pbuffer(dpy, config, pb_attribs.as_ptr()) };
    if pbuffer == 0 {
        bail!("glXCreatePbuffer failed");
    }
    let gtk_drawable = unsafe { get_drawable() };
    info!(config_id, "GLX sibling context created");
    if unsafe { make_current(dpy, pbuffer, sibling) } == 0 {
        bail!("glXMakeCurrent(sibling) failed");
    }
    unsafe {
        make_current(dpy, gtk_drawable, current);
    }
    Ok(Some(GlxSibling {
        dpy,
        ctx: sibling,
        drawable: pbuffer,
        make_current,
        get_proc,
    }))
}

fn dlopen(name: &CStr) -> Option<*mut c_void> {
    let handle = unsafe { libc::dlopen(name.as_ptr(), libc::RTLD_NOW | libc::RTLD_GLOBAL) };
    if handle.is_null() {
        None
    } else {
        Some(handle)
    }
}

fn load_sym<T>(lib: *mut c_void, name: &CStr) -> Result<T> {
    let sym = unsafe { libc::dlsym(lib, name.as_ptr()) };
    if sym.is_null() {
        bail!("missing {}", name.to_string_lossy());
    }
    Ok(unsafe { std::mem::transmute_copy(&sym) })
}

fn load_gl(get_proc: Option<GetProcFn>) -> Option<GlFns> {
    macro_rules! proc {
        ($name:literal) => {{
            let c_name = concat!($name, "\0");
            let mut ptr = std::ptr::null_mut();
            if let Some(get_proc) = get_proc {
                ptr = unsafe { get_proc(c_name.as_ptr() as *const c_char) };
            }
            if ptr.is_null() {
                ptr = unsafe { libc::dlsym(libc::RTLD_DEFAULT, c_name.as_ptr() as *const c_char) };
            }
            if ptr.is_null() {
                warn!("missing OpenGL entry {c_name}");
                return None;
            }
            unsafe { std::mem::transmute_copy(&ptr) }
        }};
    }
    Some(GlFns {
        gen_textures: proc!("glGenTextures"),
        bind_texture: proc!("glBindTexture"),
        tex_image_2d: proc!("glTexImage2D"),
        tex_parameteri: proc!("glTexParameteri"),
        gen_framebuffers: proc!("glGenFramebuffers"),
        bind_framebuffer: proc!("glBindFramebuffer"),
        framebuffer_texture_2d: proc!("glFramebufferTexture2D"),
        flush: proc!("glFlush"),
        fence_sync: proc!("glFenceSync"),
        delete_sync: proc!("glDeleteSync"),
        wait_sync: proc!("glWaitSync"),
        clear: proc!("glClear"),
        clear_color: proc!("glClearColor"),
        use_program: proc!("glUseProgram"),
        uniform1i: proc!("glUniform1i"),
        uniform1f: proc!("glUniform1f"),
        gen_vertex_arrays: proc!("glGenVertexArrays"),
        bind_vertex_array: proc!("glBindVertexArray"),
        gen_buffers: proc!("glGenBuffers"),
        bind_buffer: proc!("glBindBuffer"),
        buffer_data: proc!("glBufferData"),
        enable_vertex_attrib: proc!("glEnableVertexAttribArray"),
        vertex_attrib_pointer: proc!("glVertexAttribPointer"),
        draw_arrays: proc!("glDrawArrays"),
        active_texture: proc!("glActiveTexture"),
        create_shader: proc!("glCreateShader"),
        shader_source: proc!("glShaderSource"),
        compile_shader: proc!("glCompileShader"),
        get_shader_iv: proc!("glGetShaderiv"),
        get_shader_info_log: proc!("glGetShaderInfoLog"),
        create_program: proc!("glCreateProgram"),
        attach_shader: proc!("glAttachShader"),
        link_program: proc!("glLinkProgram"),
        bind_attrib_location: proc!("glBindAttribLocation"),
        get_program_iv: proc!("glGetProgramiv"),
        get_program_info_log: proc!("glGetProgramInfoLog"),
        get_uniform_location: proc!("glGetUniformLocation"),
    })
}

fn build_program(gl: GlFns, es: bool) -> Option<(u32, u32, c_int, c_int)> {
    let (vs_src, fs_src): (&[u8], &[u8]) = if es {
        (
            b"#version 100\nattribute vec2 position;\nvarying vec2 uv;\nvoid main(){gl_Position=vec4(position,0.0,1.0);uv=position*vec2(0.5,0.5)+vec2(0.5,0.5);}\n\0",
            b"#version 100\nprecision mediump float;\nvarying vec2 uv;\nuniform sampler2D tex;\nuniform float vflip;\nvoid main(){vec2 t=vec2(uv.x,mix(uv.y,1.0-uv.y,vflip));gl_FragColor=texture2D(tex,t);}\n\0",
        )
    } else {
        (
            b"#version 150\nin vec2 position;\nout vec2 uv;\nvoid main(){gl_Position=vec4(position,0.0,1.0);uv=position*vec2(0.5,0.5)+vec2(0.5,0.5);}\n\0",
            b"#version 150\nin vec2 uv;\nuniform sampler2D tex;\nuniform float vflip;\nout vec4 color;\nvoid main(){vec2 t=vec2(uv.x,mix(uv.y,1.0-uv.y,vflip));color=texture(tex,t);}\n\0",
        )
    };
    let vs = compile_shader(gl, GL_VERTEX_SHADER, vs_src)?;
    let fs = compile_shader(gl, GL_FRAGMENT_SHADER, fs_src)?;
    let program = unsafe { (gl.create_program)() };
    unsafe {
        (gl.attach_shader)(program, vs);
        (gl.attach_shader)(program, fs);
        (gl.bind_attrib_location)(program, 0, c"position".as_ptr());
        (gl.link_program)(program);
    }
    let mut status = 0;
    unsafe { (gl.get_program_iv)(program, GL_LINK_STATUS, &mut status) };
    if status == 0 {
        let mut len = 0i32;
        unsafe { (gl.get_program_info_log)(program, 0, &mut len, std::ptr::null_mut()) };
        let mut buf = vec![0u8; (len.max(1) as usize) + 1];
        unsafe {
            (gl.get_program_info_log)(program, buf.len() as i32, &mut len, buf.as_mut_ptr() as *mut c_char);
        }
        error!("shader link: {}", String::from_utf8_lossy(&buf));
        return None;
    }
    let tex_loc = unsafe { (gl.get_uniform_location)(program, c"tex".as_ptr()) };
    let flip_loc = unsafe { (gl.get_uniform_location)(program, c"vflip".as_ptr()) };
    let mut vao = 0u32;
    let mut vbo = 0u32;
    let verts: [f32; 8] = [-1.0, -1.0, 1.0, -1.0, -1.0, 1.0, 1.0, 1.0];
    unsafe {
        (gl.gen_vertex_arrays)(1, &mut vao);
        (gl.bind_vertex_array)(vao);
        (gl.gen_buffers)(1, &mut vbo);
        (gl.bind_buffer)(GL_ARRAY_BUFFER, vbo);
        (gl.buffer_data)(
            GL_ARRAY_BUFFER,
            std::mem::size_of_val(&verts) as isize,
            verts.as_ptr() as *const c_void,
            GL_STATIC_DRAW,
        );
        (gl.enable_vertex_attrib)(0);
        (gl.vertex_attrib_pointer)(0, 2, GL_FLOAT, 0, 0, std::ptr::null());
        (gl.bind_vertex_array)(0);
    }
    Some((program, vao, tex_loc, flip_loc))
}

fn compile_shader(gl: GlFns, kind: u32, src: &[u8]) -> Option<u32> {
    let shader = unsafe { (gl.create_shader)(kind) };
    let ptr = src.as_ptr() as *const c_char;
    unsafe {
        (gl.shader_source)(shader, 1, &ptr, std::ptr::null());
        (gl.compile_shader)(shader);
    }
    let mut status = 0;
    unsafe { (gl.get_shader_iv)(shader, GL_COMPILE_STATUS, &mut status) };
    if status == 0 {
        let mut buf = vec![0u8; 1024];
        let mut len = 0i32;
        unsafe {
            (gl.get_shader_info_log)(
                shader,
                buf.len() as i32,
                &mut len,
                buf.as_mut_ptr() as *mut c_char,
            );
        }
        let end = buf.iter().position(|b| *b == 0).unwrap_or(buf.len());
        error!("shader compile: {}", String::from_utf8_lossy(&buf[..end]));
        return None;
    }
    Some(shader)
}

fn inner_of<'a>(opaque: *mut c_void) -> &'a Inner {
    unsafe { &*(opaque as *const Inner) }
}

unsafe extern "C" fn setup_cb(
    data: *mut *mut c_void,
    _cfg: *const c_void,
    _out: *mut c_void,
) -> bool {
    let inner = inner_of(unsafe { *data });
    let mut ready = inner.ready.lock();
    if !ready.done {
        inner
            .ready_cv
            .wait_while_for(&mut ready, |r| !r.done, Duration::from_secs(5));
    }
    ready.ok
}

unsafe extern "C" fn cleanup_cb(_opaque: *mut c_void) {}

unsafe extern "C" fn set_window_cb(
    opaque: *mut c_void,
    resize: Option<vlc_ffi::ResizeCb>,
    _move: Option<vlc_ffi::MouseMoveCb>,
    _press: Option<vlc_ffi::MouseButtonCb>,
    _release: Option<vlc_ffi::MouseButtonCb>,
    report_opaque: *mut c_void,
) {
    let inner = inner_of(opaque);
    let width;
    let height;
    {
        let mut report = inner.report.lock();
        // libVLC passes a null resize callback to detach the window, including
        // when playback reaches the end.
        report.resize = resize;
        report.opaque = report_opaque;
        width = report.width;
        height = report.height;
    }
    if let Some(resize) = resize {
        if width > 0 && height > 0 {
            unsafe { resize(report_opaque, width, height) };
        }
    }
}

unsafe extern "C" fn update_output_cb(
    opaque: *mut c_void,
    cfg: *const vlc_ffi::libvlc_video_render_cfg_t,
    out: *mut vlc_ffi::libvlc_video_output_cfg_t,
) -> bool {
    let inner = inner_of(opaque);
    let width = unsafe { (*cfg).width }.max(1);
    let height = unsafe { (*cfg).height }.max(1);
    let mut gpu = inner.gpu.lock();
    let Some(gl) = gpu.gl else {
        return false;
    };
    for i in 0..3 {
        unsafe {
            (gl.bind_texture)(GL_TEXTURE_2D, gpu.textures[i]);
            (gl.tex_image_2d)(
                GL_TEXTURE_2D,
                0,
                GL_RGBA as c_int,
                width as i32,
                height as i32,
                0,
                GL_RGBA,
                GL_UNSIGNED_BYTE,
                std::ptr::null(),
            );
            if gpu.fbos[i] == 0 {
                let mut fbo = 0u32;
                (gl.gen_framebuffers)(1, &mut fbo);
                gpu.fbos[i] = fbo;
            }
            (gl.bind_framebuffer)(GL_FRAMEBUFFER, gpu.fbos[i]);
            (gl.framebuffer_texture_2d)(
                GL_FRAMEBUFFER,
                GL_COLOR_ATTACHMENT0,
                GL_TEXTURE_2D,
                gpu.textures[i],
                0,
            );
        }
    }
    unsafe { (gl.bind_framebuffer)(GL_FRAMEBUFFER, gpu.fbos[gpu.idx_render]) };
    gpu.width = width;
    gpu.height = height;
    unsafe {
        std::ptr::write_bytes(out, 0, 1);
        (*out).opengl_format = GL_RGBA as c_int;
        (*out).full_range = 1;
        (*out).colorspace = BT709_SPACE;
        (*out).primaries = BT709_PRIMARIES;
        (*out).transfer = SRGB_TRANSFER;
        (*out).orientation = 0;
    }
    info!(width, height, "VLC output target resized");
    true
}

unsafe extern "C" fn swap_cb(opaque: *mut c_void) {
    let inner = inner_of(opaque);
    {
        let mut gpu = inner.gpu.lock();
        gpu.updated = true;
        let next = gpu.idx_swap;
        gpu.idx_swap = gpu.idx_render;
        gpu.idx_render = next;
        let render = gpu.idx_render;
        if let Some(gl) = gpu.gl {
            if gpu.fbos[render] != 0 {
                unsafe { (gl.bind_framebuffer)(GL_FRAMEBUFFER, gpu.fbos[render]) };
            }
        }
    }
    let n = inner.swaps.fetch_add(1, Ordering::Relaxed) + 1;
    if n == 1 || n % 60 == 0 {
        info!("libVLC presented frame {n}");
    }
    let widget_ptr = inner.widget_ptr;
    glib::idle_add_once(move || {
        let area: gtk::GLArea =
            unsafe { glib::translate::from_glib_none(widget_ptr as *mut gtk::ffi::GtkGLArea) };
        area.queue_render();
    });
}

unsafe extern "C" fn make_current_cb(opaque: *mut c_void, enter: bool) -> bool {
    let inner = inner_of(opaque);
    let mut gpu = inner.gpu.lock();
    if enter {
        if !enter_sibling(&gpu) {
            return false;
        }
        reap_fences(&mut gpu);
        let slot = gpu.idx_render;
        gpu.bound_slot = Some(slot);
        if let Some(gl) = gpu.gl {
            let fbo = gpu.fbos[slot];
            if fbo != 0 {
                unsafe { (gl.bind_framebuffer)(GL_FRAMEBUFFER, fbo) };
            }
        }
        true
    } else {
        if let Some(gl) = gpu.gl {
            if let Some(slot) = gpu.bound_slot.take() {
                let sync = unsafe { (gl.fence_sync)(GL_SYNC_GPU_COMMANDS_COMPLETE, 0) };
                unsafe { (gl.flush)() };
                let previous = gpu.fences[slot];
                if !previous.is_null() {
                    gpu.retire.push(previous);
                }
                gpu.fences[slot] = sync;
            }
        }
        leave_sibling(&gpu);
        true
    }
}

unsafe extern "C" fn get_proc_cb(opaque: *mut c_void, name: *const c_char) -> *mut c_void {
    let inner = inner_of(opaque);
    let getter = {
        let gpu = inner.gpu.lock();
        proc_from(&gpu)
    };
    if let Some(get_proc) = getter {
        let ptr = unsafe { get_proc(name) };
        if !ptr.is_null() {
            return ptr;
        }
    }
    unsafe { libc::dlsym(libc::RTLD_DEFAULT, name) }
}

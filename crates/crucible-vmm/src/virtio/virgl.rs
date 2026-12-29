//! Dynamic `libvirglrenderer.so.1` 3D backend for `virtio-gpu` (Virgl2 OpenGL + Vulkan Venus).
//!
//! Loaded at runtime via `dlopen` so Crucible builds with zero `-devel` packages and
//! gracefully degrades to 2D scanout when `libvirglrenderer` or a host DRM render node
//! is unavailable.
//!
//! All `virgl_renderer_*` C calls execute exclusively on a single dedicated OS thread
//! (`crucible-virgl-3d`) so EGL context thread-affinity is strictly preserved regardless
//! of whether commands arrive from the `VirtioPciDevice` epoll worker, a vCPU thread, or
//! teardown on the main thread (eliminating `EGL_BAD_ACCESS` / libepoxy aborts).

#![allow(
    unsafe_code,
    reason = "Audited dynamic FFI bindings to libvirglrenderer.so.1 for Virgl2/Venus 3D acceleration"
)]

use std::collections::HashMap;
use std::ffi::{CStr, CString, c_char, c_int, c_uint, c_void};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::path::PathBuf;
use std::sync::mpsc::{self, SyncSender};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread::{self, JoinHandle};

use vmm_sys_util::eventfd::EventFd;

/// VirtIO-GPU capset IDs (from Linux `virtio_gpu.h` / Mesa).
pub const CAPSET_VIRGL: u32 = 1;
pub const CAPSET_VIRGL2: u32 = 2;
pub const CAPSET_VENUS: u32 = 4;

// `virgl_renderer_init` flags (from `virglrenderer.h`).
const VIRGL_RENDERER_USE_EGL: c_int = 1 << 0;
const VIRGL_RENDERER_THREAD_SYNC: c_int = 1 << 1;
const VIRGL_RENDERER_USE_SURFACELESS: c_int = 1 << 3;
const VIRGL_RENDERER_USE_EXTERNAL_BLOB: c_int = 1 << 5;
const VIRGL_RENDERER_VENUS: c_int = 1 << 6;
const VIRGL_RENDERER_ASYNC_FENCE_CB: c_int = 1 << 8;
const VIRGL_RENDERER_RENDER_SERVER: c_int = 1 << 9;

const EPOLL_TOKEN_STOP: u64 = u64::MAX;

const VIRGL_RENDERER_CALLBACKS_VERSION: c_int = 3;
const VIRGL_RENDERER_STRUCTURE_TYPE_EXPORT_QUERY: u32 = 1 << 0;
const VIRGL_RENDERER_RESOURCE_INFO_EXT_VERSION: c_int = 0;

pub const VIRGL_RENDERER_BLOB_FD_TYPE_DMABUF: u32 = 1;
pub const VIRGL_RENDERER_BLOB_FD_TYPE_OPAQUE: u32 = 2;
pub const VIRGL_RENDERER_BLOB_FD_TYPE_SHM: u32 = 3;

pub const VIRGL_RENDERER_FENCE_FLAG_MERGEABLE: u32 = 1 << 0;

/// DRM_FORMAT_MOD_INVALID sentinel when a driver does not report an explicit modifier.
pub const DRM_FORMAT_MOD_INVALID: u64 = 0x00ff_ffff_ffff_ffff;

/// A retired GPU fence reported by `virglrenderer`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RetiredFence {
    pub ctx_id: u32,
    pub ring_idx: u32,
    pub fence_id: u64,
}

/// Advertised 3D capset metadata returned by `virgl_renderer_get_cap_set`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CapsetInfo {
    pub id: u32,
    pub max_version: u32,
    pub max_size: u32,
}

/// Exported zero-copy DMA-BUF descriptor for a 3D or blob scanout resource.
#[derive(Debug)]
pub struct ExportedDmaBuf {
    pub fd: OwnedFd,
    pub width: u32,
    pub height: u32,
    pub stride: u32,
    pub offset: u32,
    pub fourcc: u32,
    pub modifier: u64,
    pub y0_top: bool,
}

/// `struct virgl_box` from `virglrenderer`.
#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct VirglBox {
    pub x: u32,
    pub y: u32,
    pub z: u32,
    pub w: u32,
    pub h: u32,
    pub d: u32,
}

/// `struct virgl_renderer_resource_create_args` from `virglrenderer.h`.
#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct VirglResourceCreateArgs {
    pub handle: u32,
    pub target: u32,
    pub format: u32,
    pub bind: u32,
    pub width: u32,
    pub height: u32,
    pub depth: u32,
    pub array_size: u32,
    pub last_level: u32,
    pub nr_samples: u32,
    pub flags: u32,
}

/// `struct virgl_renderer_resource_create_blob_args` from `virglrenderer.h`.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct VirglResourceCreateBlobArgs {
    pub res_handle: u32,
    pub ctx_id: u32,
    pub blob_mem: u32,
    pub blob_flags: u32,
    pub blob_id: u64,
    pub size: u64,
    pub iovecs: *const libc::iovec,
    pub num_iovs: u32,
}

#[repr(C)]
struct VirglRendererCallbacks {
    version: c_int,
    write_fence: Option<unsafe extern "C" fn(*mut c_void, u32)>,
    create_gl_context: Option<unsafe extern "C" fn(*mut c_void, c_int, *mut c_void) -> *mut c_void>,
    destroy_gl_context: Option<unsafe extern "C" fn(*mut c_void, *mut c_void)>,
    make_current: Option<unsafe extern "C" fn(*mut c_void, c_int, *mut c_void) -> c_int>,
    get_drm_fd: Option<unsafe extern "C" fn(*mut c_void) -> c_int>,
    write_context_fence: Option<unsafe extern "C" fn(*mut c_void, u32, u32, u64)>,
    get_server_fd: Option<unsafe extern "C" fn(*mut c_void, u32) -> c_int>,
}

#[repr(C)]
#[derive(Default)]
struct VirglRendererHdr {
    stype: u32,
    stype_version: u32,
    size: u32,
}

#[repr(C)]
#[derive(Default)]
struct VirglRendererExportQuery {
    hdr: VirglRendererHdr,
    in_resource_id: u32,
    out_num_fds: u32,
    in_export_fds: u32,
    out_fourcc: u32,
    pad: u32,
    out_fds: [i32; 4],
    out_strides: [u32; 4],
    out_offsets: [u32; 4],
    out_modifier: u64,
}

#[repr(C)]
#[derive(Default)]
struct VirglRendererResourceInfo {
    handle: u32,
    virgl_format: u32,
    width: u32,
    height: u32,
    depth: u32,
    flags: u32,
    tex_id: u32,
    stride: u32,
    drm_fourcc: c_int,
    fd: c_int,
}

#[repr(C)]
struct VirglRendererResourceInfoExt {
    version: c_int,
    base: VirglRendererResourceInfo,
    has_dmabuf_export: bool,
    planes: c_int,
    modifiers: u64,
    d3d_tex2d: *mut c_void,
}

impl Default for VirglRendererResourceInfoExt {
    fn default() -> Self {
        Self {
            version: VIRGL_RENDERER_RESOURCE_INFO_EXT_VERSION,
            base: VirglRendererResourceInfo::default(),
            has_dmabuf_export: false,
            planes: 0,
            modifiers: DRM_FORMAT_MOD_INVALID,
            d3d_tex2d: std::ptr::null_mut(),
        }
    }
}

type FnInit = unsafe extern "C" fn(*mut c_void, c_int, *mut VirglRendererCallbacks) -> c_int;
type FnCleanup = unsafe extern "C" fn(*mut c_void);
type FnReset = unsafe extern "C" fn();
type FnPoll = unsafe extern "C" fn();
type FnGetPollFd = unsafe extern "C" fn() -> c_int;
type FnGetCapSet = unsafe extern "C" fn(u32, *mut u32, *mut u32);
type FnFillCaps = unsafe extern "C" fn(u32, u32, *mut c_void);
type FnResourceCreate =
    unsafe extern "C" fn(*mut VirglResourceCreateArgs, *mut libc::iovec, u32) -> c_int;
type FnResourceUnref = unsafe extern "C" fn(u32);
type FnResourceAttachIov = unsafe extern "C" fn(c_int, *mut libc::iovec, c_int) -> c_int;
type FnResourceDetachIov = unsafe extern "C" fn(c_int, *mut *mut libc::iovec, *mut c_int);
type FnTransferWriteIov = unsafe extern "C" fn(
    u32,
    u32,
    c_int,
    u32,
    u32,
    *mut VirglBox,
    u64,
    *mut libc::iovec,
    c_uint,
) -> c_int;
type FnTransferReadIov = unsafe extern "C" fn(
    u32,
    u32,
    u32,
    u32,
    u32,
    *mut VirglBox,
    u64,
    *mut libc::iovec,
    c_int,
) -> c_int;
type FnSubmitCmd = unsafe extern "C" fn(*mut c_void, c_int, c_int) -> c_int;
type FnContextCreate = unsafe extern "C" fn(u32, u32, *const c_char) -> c_int;
type FnContextCreateWithFlags = unsafe extern "C" fn(u32, u32, u32, *const c_char) -> c_int;
type FnContextDestroy = unsafe extern "C" fn(u32);
type FnCtxAttachResource = unsafe extern "C" fn(c_int, c_int);
type FnCtxDetachResource = unsafe extern "C" fn(c_int, c_int);
type FnCreateFence = unsafe extern "C" fn(c_int, u32) -> c_int;
type FnContextCreateFence = unsafe extern "C" fn(u32, u32, u32, u64) -> c_int;
type FnContextPoll = unsafe extern "C" fn(u32);
type FnContextGetPollFd = unsafe extern "C" fn(u32) -> c_int;
type FnGetCursorData = unsafe extern "C" fn(u32, *mut u32, *mut u32) -> *mut c_void;
type FnResourceGetInfoExt = unsafe extern "C" fn(c_int, *mut VirglRendererResourceInfoExt) -> c_int;
type FnGetFdForTexture2 = unsafe extern "C" fn(u32, *mut c_int, *mut c_int, *mut c_int) -> c_int;
type FnExecute = unsafe extern "C" fn(*mut c_void, u32) -> c_int;
type FnResourceCreateBlob = unsafe extern "C" fn(*const VirglResourceCreateBlobArgs) -> c_int;
type FnResourceMap = unsafe extern "C" fn(u32, *mut *mut c_void, *mut u64) -> c_int;
type FnResourceUnmap = unsafe extern "C" fn(u32) -> c_int;
type FnResourceGetMapInfo = unsafe extern "C" fn(u32, *mut u32) -> c_int;
type FnResourceExportBlob = unsafe extern "C" fn(u32, *mut u32, *mut c_int) -> c_int;

struct VirglLib {
    _handle: *mut c_void,
    init: FnInit,
    cleanup: FnCleanup,
    reset: FnReset,
    poll: FnPoll,
    get_poll_fd: FnGetPollFd,
    get_cap_set: FnGetCapSet,
    fill_caps: FnFillCaps,
    resource_create: FnResourceCreate,
    resource_unref: FnResourceUnref,
    resource_attach_iov: FnResourceAttachIov,
    resource_detach_iov: FnResourceDetachIov,
    transfer_write_iov: FnTransferWriteIov,
    transfer_read_iov: FnTransferReadIov,
    submit_cmd: FnSubmitCmd,
    context_create: FnContextCreate,
    context_create_with_flags: Option<FnContextCreateWithFlags>,
    context_destroy: FnContextDestroy,
    ctx_attach_resource: FnCtxAttachResource,
    ctx_detach_resource: FnCtxDetachResource,
    create_fence: FnCreateFence,
    context_create_fence: Option<FnContextCreateFence>,
    context_poll: Option<FnContextPoll>,
    context_get_poll_fd: Option<FnContextGetPollFd>,
    get_cursor_data: FnGetCursorData,
    resource_get_info_ext: Option<FnResourceGetInfoExt>,
    get_fd_for_texture2: Option<FnGetFdForTexture2>,
    execute: Option<FnExecute>,
    resource_create_blob: Option<FnResourceCreateBlob>,
    resource_map: Option<FnResourceMap>,
    resource_unmap: Option<FnResourceUnmap>,
    resource_get_map_info: Option<FnResourceGetMapInfo>,
    resource_export_blob: Option<FnResourceExportBlob>,
}

// SAFETY: `VirglLib` holds only function pointers loaded from a process-lifetime `dlopen` handle.
unsafe impl Send for VirglLib {}
// SAFETY: `VirglLib` function pointers are immutable after `dlopen`.
unsafe impl Sync for VirglLib {}

impl VirglLib {
    fn load() -> Option<&'static Self> {
        static LIB: OnceLock<Option<VirglLib>> = OnceLock::new();
        LIB.get_or_init(Self::try_dlopen).as_ref()
    }

    fn try_dlopen() -> Option<Self> {
        let mut candidates: Vec<CString> = Vec::new();
        if let Ok(custom) = std::env::var("CRUCIBLE_VIRGLRENDERER_PATH")
            && let Ok(c) = CString::new(custom)
        {
            candidates.push(c);
        }
        for name in [
            "libvirglrenderer.so.1",
            "libvirglrenderer.so",
            "/app/lib/libvirglrenderer.so.1",
            "/usr/lib64/libvirglrenderer.so.1",
            "/lib64/libvirglrenderer.so.1",
            "/usr/lib/x86_64-linux-gnu/libvirglrenderer.so.1",
            "/usr/lib/libvirglrenderer.so.1",
        ] {
            if let Ok(c) = CString::new(name) {
                candidates.push(c);
            }
        }
        if let Ok(home) = std::env::var("HOME") {
            let p = PathBuf::from(home).join(".nix-profile/lib/libvirglrenderer.so.1");
            if p.exists()
                && let Ok(c) = CString::new(p.to_string_lossy().as_bytes())
            {
                candidates.push(c);
            }
        }
        if let Ok(entries) = std::fs::read_dir("/nix/store") {
            let mut nix_matches: Vec<PathBuf> = entries
                .flatten()
                .filter_map(|e| {
                    let name = e.file_name();
                    let s = name.to_string_lossy();
                    if s.contains("virglrenderer-") && !s.ends_with(".drv") {
                        let lib = e.path().join("lib/libvirglrenderer.so.1");
                        if lib.exists() {
                            return Some(lib);
                        }
                    }
                    None
                })
                .collect();
            nix_matches.sort();
            nix_matches.reverse();
            for p in nix_matches {
                if let Ok(c) = CString::new(p.to_string_lossy().as_bytes()) {
                    candidates.push(c);
                }
            }
        }

        let mut handle = std::ptr::null_mut();
        for cand in &candidates {
            // SAFETY: `cand` is a valid NUL-terminated library path/soname.
            let h = unsafe { libc::dlopen(cand.as_ptr(), libc::RTLD_NOW | libc::RTLD_LOCAL) };
            if !h.is_null() {
                handle = h;
                break;
            }
        }
        if handle.is_null() {
            return None;
        }

        macro_rules! sym {
            ($name:literal, $ty:ty) => {{
                let cname = CStr::from_bytes_with_nul(concat!($name, "\0").as_bytes()).ok()?;
                // SAFETY: `handle` is valid and `cname` is a static NUL-terminated symbol name.
                let ptr = unsafe { libc::dlsym(handle, cname.as_ptr()) };
                if ptr.is_null() {
                    return None;
                }
                // SAFETY: `virglrenderer.h` ABI matches `$ty`.
                unsafe { std::mem::transmute::<*mut c_void, $ty>(ptr) }
            }};
        }
        macro_rules! opt_sym {
            ($name:literal, $ty:ty) => {{
                CStr::from_bytes_with_nul(concat!($name, "\0").as_bytes())
                    .ok()
                    .and_then(|cname| {
                        // SAFETY: `handle` is valid and `cname` is a static NUL-terminated symbol name.
                        let ptr = unsafe { libc::dlsym(handle, cname.as_ptr()) };
                        if ptr.is_null() {
                            None
                        } else {
                            // SAFETY: `virglrenderer.h` ABI matches `$ty`.
                            Some(unsafe { std::mem::transmute::<*mut c_void, $ty>(ptr) })
                        }
                    })
            }};
        }

        Some(Self {
            _handle: handle,
            init: sym!("virgl_renderer_init", FnInit),
            cleanup: sym!("virgl_renderer_cleanup", FnCleanup),
            reset: sym!("virgl_renderer_reset", FnReset),
            poll: sym!("virgl_renderer_poll", FnPoll),
            get_poll_fd: sym!("virgl_renderer_get_poll_fd", FnGetPollFd),
            get_cap_set: sym!("virgl_renderer_get_cap_set", FnGetCapSet),
            fill_caps: sym!("virgl_renderer_fill_caps", FnFillCaps),
            resource_create: sym!("virgl_renderer_resource_create", FnResourceCreate),
            resource_unref: sym!("virgl_renderer_resource_unref", FnResourceUnref),
            resource_attach_iov: sym!("virgl_renderer_resource_attach_iov", FnResourceAttachIov),
            resource_detach_iov: sym!("virgl_renderer_resource_detach_iov", FnResourceDetachIov),
            transfer_write_iov: sym!("virgl_renderer_transfer_write_iov", FnTransferWriteIov),
            transfer_read_iov: sym!("virgl_renderer_transfer_read_iov", FnTransferReadIov),
            submit_cmd: sym!("virgl_renderer_submit_cmd", FnSubmitCmd),
            context_create: sym!("virgl_renderer_context_create", FnContextCreate),
            context_create_with_flags: opt_sym!(
                "virgl_renderer_context_create_with_flags",
                FnContextCreateWithFlags
            ),
            context_destroy: sym!("virgl_renderer_context_destroy", FnContextDestroy),
            ctx_attach_resource: sym!("virgl_renderer_ctx_attach_resource", FnCtxAttachResource),
            ctx_detach_resource: sym!("virgl_renderer_ctx_detach_resource", FnCtxDetachResource),
            create_fence: sym!("virgl_renderer_create_fence", FnCreateFence),
            context_create_fence: opt_sym!(
                "virgl_renderer_context_create_fence",
                FnContextCreateFence
            ),
            context_poll: opt_sym!("virgl_renderer_context_poll", FnContextPoll),
            context_get_poll_fd: opt_sym!("virgl_renderer_context_get_poll_fd", FnContextGetPollFd),
            get_cursor_data: sym!("virgl_renderer_get_cursor_data", FnGetCursorData),
            resource_get_info_ext: opt_sym!(
                "virgl_renderer_resource_get_info_ext",
                FnResourceGetInfoExt
            ),
            get_fd_for_texture2: opt_sym!("virgl_renderer_get_fd_for_texture2", FnGetFdForTexture2),
            execute: opt_sym!("virgl_renderer_execute", FnExecute),
            resource_create_blob: opt_sym!(
                "virgl_renderer_resource_create_blob",
                FnResourceCreateBlob
            ),
            resource_map: opt_sym!("virgl_renderer_resource_map", FnResourceMap),
            resource_unmap: opt_sym!("virgl_renderer_resource_unmap", FnResourceUnmap),
            resource_get_map_info: opt_sym!(
                "virgl_renderer_resource_get_map_info",
                FnResourceGetMapInfo
            ),
            resource_export_blob: opt_sym!(
                "virgl_renderer_resource_export_blob",
                FnResourceExportBlob
            ),
        })
    }
}

struct CallbackState {
    retired_fences: Mutex<Vec<RetiredFence>>,
    wake_fd: Arc<EventFd>,
}

unsafe extern "C" fn cb_write_fence(cookie: *mut c_void, fence: u32) {
    if cookie.is_null() {
        return;
    }
    // SAFETY: `cookie` points to the heap-pinned `CallbackState` owned by the virgl thread.
    let state = unsafe { &*(cookie.cast::<CallbackState>()) };
    state
        .retired_fences
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .push(RetiredFence {
            ctx_id: 0,
            ring_idx: 0,
            fence_id: u64::from(fence),
        });
    let _ = state.wake_fd.write(1);
}

unsafe extern "C" fn cb_write_context_fence(
    cookie: *mut c_void,
    ctx_id: u32,
    ring_idx: u32,
    fence_id: u64,
) {
    if cookie.is_null() {
        return;
    }
    // SAFETY: `cookie` points to the heap-pinned `CallbackState` owned by the virgl thread.
    let state = unsafe { &*(cookie.cast::<CallbackState>()) };
    state
        .retired_fences
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .push(RetiredFence {
            ctx_id,
            ring_idx,
            fence_id,
        });
    let _ = state.wake_fd.write(1);
}

unsafe extern "C" fn cb_get_drm_fd(_cookie: *mut c_void) -> c_int {
    open_drm_render_node()
}

fn open_drm_render_node() -> c_int {
    let mut candidates = Vec::new();
    if let Ok(env_node) = std::env::var("CRUCIBLE_DRM_RENDER_NODE") {
        candidates.push(env_node);
    }
    if let Ok(entries) = std::fs::read_dir("/dev/dri") {
        let mut nodes: Vec<(u32, String)> = entries
            .flatten()
            .filter_map(|e| {
                let name = e.file_name().into_string().ok()?;
                let num: u32 = name.strip_prefix("renderD")?.parse().ok()?;
                Some((num, e.path().to_string_lossy().into_owned()))
            })
            .collect();
        nodes.sort_by_key(|(num, _)| *num);
        candidates.extend(nodes.into_iter().map(|(_, path)| path));
    }
    if candidates.is_empty() {
        candidates.push("/dev/dri/renderD128".to_owned());
        candidates.push("/dev/dri/renderD129".to_owned());
    }
    for path in candidates {
        if let Ok(cpath) = CString::new(path) {
            // SAFETY: `cpath` is a valid NUL-terminated path; `virglrenderer` owns the returned fd.
            let fd = unsafe { libc::open(cpath.as_ptr(), libc::O_RDWR | libc::O_CLOEXEC) };
            if fd >= 0 {
                return fd;
            }
        }
    }
    -1
}

/// Process-global guard because `virglrenderer` uses C globals internally.
static VIRGL_ACTIVE_LOCK: Mutex<bool> = Mutex::new(false);

/// Configures host `GBM_BACKENDS_PATH`, `LIBGL_DRIVERS_PATH`, and (when using a
/// Nix-packaged `virgl_render_server` on a non-NixOS host) `LD_LIBRARY_PATH` so
/// Nix-linked `libgbm` and `virgl_render_server` can `dlopen` the host's Mesa GBM,
/// DRI, and Vulkan ICD drivers (e.g., `libvulkan_radeon.so` + `libLLVM.so`).
///
/// Safe to call early at process startup (e.g., `vmm-worker` entry) before spawning threads.
pub fn ensure_host_graphics_env() {
    if std::path::Path::new("/.flatpak-info").exists()
        || std::path::Path::new("/run/opengl-driver/lib/gbm").exists()
    {
        return;
    }
    if std::env::var_os("GBM_BACKENDS_PATH").is_none() {
        for dir in [
            "/usr/lib64/gbm",
            "/lib64/gbm",
            "/usr/lib/x86_64-linux-gnu/gbm",
            "/usr/lib/gbm",
        ] {
            if std::path::Path::new(dir).is_dir() {
                // SAFETY: Setting standard Mesa env var before initializing `virglrenderer`.
                unsafe { std::env::set_var("GBM_BACKENDS_PATH", dir) };
                break;
            }
        }
    }
    if std::env::var_os("LIBGL_DRIVERS_PATH").is_none() {
        for dir in [
            "/usr/lib64/dri",
            "/lib64/dri",
            "/usr/lib/x86_64-linux-gnu/dri",
            "/usr/lib/dri",
        ] {
            if std::path::Path::new(dir).is_dir() {
                // SAFETY: Setting standard Mesa env var before initializing `virglrenderer`.
                unsafe { std::env::set_var("LIBGL_DRIVERS_PATH", dir) };
                break;
            }
        }
    }
    // If host system `libvirglrenderer.so.1` is not installed and we will fall back to
    // a Nix-packaged `virglrenderer` + `virgl_render_server`, Nix's `ld-linux` does not
    // search `/usr/lib64` by default, causing `virgl_render_server` to fail `dlopen`ing
    // host Vulkan ICD dependencies (`libLLVM`, `libz`, `libelf`, `libxcb`).
    let has_system_virgl = [
        "/usr/lib64/libvirglrenderer.so.1",
        "/lib64/libvirglrenderer.so.1",
        "/usr/lib/x86_64-linux-gnu/libvirglrenderer.so.1",
        "/usr/lib/libvirglrenderer.so.1",
    ]
    .iter()
    .any(|p| std::path::Path::new(p).exists());
    if !has_system_virgl {
        for dir in ["/usr/lib64", "/usr/lib/x86_64-linux-gnu", "/usr/lib"] {
            if std::path::Path::new(dir).is_dir() {
                let current = std::env::var("LD_LIBRARY_PATH").unwrap_or_default();
                let already = current.split(':').any(|p| p == dir);
                if !already {
                    let next = if current.is_empty() {
                        dir.to_owned()
                    } else {
                        format!("{current}:{dir}")
                    };
                    // SAFETY: Called early at process startup before spawning worker threads.
                    unsafe { std::env::set_var("LD_LIBRARY_PATH", next) };
                }
                break;
            }
        }
    }
}

/// Thread-confined raw `virglrenderer` state owned exclusively by `crucible-virgl-3d`.
struct VirglInner {
    lib: &'static VirglLib,
    cb_state: Box<CallbackState>,
    _callbacks: Box<VirglRendererCallbacks>,
    capsets: Vec<CapsetInfo>,
    ctx_epoll_raw: RawFd,
    ctx_poll_fds: HashMap<u32, RawFd>,
}

impl VirglInner {
    fn init(
        lib: &'static VirglLib,
        wake_fd: Arc<EventFd>,
        ctx_epoll_raw: RawFd,
        allow_venus: bool,
    ) -> Option<(Self, Option<RawFd>, bool, bool, bool)> {
        let mut cb_state = Box::new(CallbackState {
            retired_fences: Mutex::new(Vec::new()),
            wake_fd,
        });
        let cookie_ptr: *mut c_void = (&mut *cb_state as *mut CallbackState).cast::<c_void>();

        let mut callbacks = Box::new(VirglRendererCallbacks {
            version: VIRGL_RENDERER_CALLBACKS_VERSION,
            write_fence: Some(cb_write_fence),
            create_gl_context: None,
            destroy_gl_context: None,
            make_current: None,
            get_drm_fd: Some(cb_get_drm_fd),
            write_context_fence: Some(cb_write_context_fence),
            get_server_fd: None,
        });

        let base_flags =
            VIRGL_RENDERER_USE_EGL | VIRGL_RENDERER_USE_SURFACELESS | VIRGL_RENDERER_THREAD_SYNC;
        let async_base = base_flags | VIRGL_RENDERER_ASYNC_FENCE_CB;
        let mut tiers = Vec::new();
        if allow_venus {
            tiers.extend_from_slice(&[
                async_base
                    | VIRGL_RENDERER_USE_EXTERNAL_BLOB
                    | VIRGL_RENDERER_VENUS
                    | VIRGL_RENDERER_RENDER_SERVER,
                async_base | VIRGL_RENDERER_USE_EXTERNAL_BLOB | VIRGL_RENDERER_VENUS,
                base_flags
                    | VIRGL_RENDERER_USE_EXTERNAL_BLOB
                    | VIRGL_RENDERER_VENUS
                    | VIRGL_RENDERER_RENDER_SERVER,
                base_flags | VIRGL_RENDERER_USE_EXTERNAL_BLOB | VIRGL_RENDERER_VENUS,
            ]);
        }
        tiers.extend_from_slice(&[
            async_base | VIRGL_RENDERER_USE_EXTERNAL_BLOB,
            base_flags | VIRGL_RENDERER_USE_EXTERNAL_BLOB,
            base_flags,
        ]);

        let mut init_flags = None;
        for flags in tiers {
            // SAFETY: `cookie_ptr` and `callbacks` remain heap-pinned on this thread.
            let rc = unsafe { (lib.init)(cookie_ptr, flags, &mut *callbacks) };
            if rc == 0 {
                init_flags = Some(flags);
                break;
            }
            // Clean up any partial EGL/renderer state before attempting a lower tier.
            // SAFETY: Cleaning up failed init on the same thread.
            unsafe { (lib.cleanup)(cookie_ptr) };
        }

        let flags = init_flags?;

        let mut capsets = Vec::new();
        for cap_id in [CAPSET_VIRGL, CAPSET_VIRGL2, CAPSET_VENUS] {
            let mut max_ver = 0u32;
            let mut max_size = 0u32;
            // SAFETY: `virgl_renderer_init` succeeded on this thread.
            unsafe {
                (lib.get_cap_set)(cap_id, &mut max_ver, &mut max_size);
            }
            if max_size > 0 {
                capsets.push(CapsetInfo {
                    id: cap_id,
                    max_version: max_ver,
                    max_size,
                });
            }
        }

        // Per `virglrenderer.h`, when `VIRGL_RENDERER_ASYNC_FENCE_CB` is active,
        // `write_fence` is invoked directly from the sync thread (waking `wake_fd`)
        // and `virgl_renderer_get_poll_fd` should not be monitored.
        let poll_fd = if (flags & VIRGL_RENDERER_ASYNC_FENCE_CB) != 0 {
            None
        } else {
            // SAFETY: `virglrenderer` is initialized on this thread.
            let raw_poll_fd = unsafe { (lib.get_poll_fd)() };
            (raw_poll_fd >= 0).then_some(raw_poll_fd)
        };
        let supports_venus =
            (flags & VIRGL_RENDERER_VENUS) != 0 && capsets.iter().any(|c| c.id == CAPSET_VENUS);
        let supports_blob = lib.resource_create_blob.is_some()
            && lib.resource_map.is_some()
            && lib.resource_unmap.is_some();
        let supports_context_init =
            lib.context_create_with_flags.is_some() && lib.context_create_fence.is_some();

        Some((
            Self {
                lib,
                cb_state,
                _callbacks: callbacks,
                capsets,
                ctx_epoll_raw,
                ctx_poll_fds: HashMap::new(),
            },
            poll_fd,
            supports_blob,
            supports_context_init,
            supports_venus,
        ))
    }

    fn register_ctx_poll_fd(&mut self, ctx_id: u32) {
        let Some(get_fd) = self.lib.context_get_poll_fd else {
            return;
        };
        // SAFETY: `ctx_id` was just created on this thread.
        let fd = unsafe { get_fd(ctx_id) };
        if fd < 0 {
            return;
        }
        let mut ev = libc::epoll_event {
            events: libc::EPOLLIN as u32,
            u64: u64::from(ctx_id),
        };
        // SAFETY: `ctx_epoll_raw` and `fd` are valid open fds.
        if unsafe { libc::epoll_ctl(self.ctx_epoll_raw, libc::EPOLL_CTL_ADD, fd, &mut ev) } == 0 {
            self.ctx_poll_fds.insert(ctx_id, fd);
        }
    }

    fn unregister_ctx_poll_fd(&mut self, ctx_id: u32) {
        if let Some(fd) = self.ctx_poll_fds.remove(&ctx_id) {
            // SAFETY: Removing `fd` before `virglrenderer` closes it on context destruction.
            let _ = unsafe {
                libc::epoll_ctl(
                    self.ctx_epoll_raw,
                    libc::EPOLL_CTL_DEL,
                    fd,
                    std::ptr::null_mut(),
                )
            };
        }
    }

    fn unregister_all_ctx_poll_fds(&mut self) {
        for (_, fd) in self.ctx_poll_fds.drain() {
            // SAFETY: Removing `fd` before `virglrenderer` closes it on reset/cleanup.
            let _ = unsafe {
                libc::epoll_ctl(
                    self.ctx_epoll_raw,
                    libc::EPOLL_CTL_DEL,
                    fd,
                    std::ptr::null_mut(),
                )
            };
        }
    }

    fn export_dmabuf(
        &self,
        res_id: u32,
        fallback_w: u32,
        fallback_h: u32,
        fallback_fourcc: u32,
        fallback_stride: u32,
        fallback_offset: u32,
    ) -> Option<ExportedDmaBuf> {
        if let Some(exec) = self.lib.execute {
            let mut query = VirglRendererExportQuery {
                hdr: VirglRendererHdr {
                    stype: VIRGL_RENDERER_STRUCTURE_TYPE_EXPORT_QUERY,
                    stype_version: 0,
                    size: std::mem::size_of::<VirglRendererExportQuery>() as u32,
                },
                in_resource_id: res_id,
                in_export_fds: 1,
                out_fds: [-1; 4],
                out_modifier: DRM_FORMAT_MOD_INVALID,
                ..Default::default()
            };
            // SAFETY: `query` is a properly sized `VirglRendererExportQuery`.
            let rc = unsafe {
                exec(
                    (&mut query as *mut VirglRendererExportQuery).cast::<c_void>(),
                    std::mem::size_of::<VirglRendererExportQuery>() as u32,
                )
            };
            if rc == 0 && query.out_num_fds >= 1 && query.out_fds[0] >= 0 && query.out_fourcc != 0 {
                for &extra in &query.out_fds[1..query.out_num_fds.min(4) as usize] {
                    if extra >= 0 && extra != query.out_fds[0] {
                        // SAFETY: `extra` is an owned fd returned by `EXPORT_QUERY`.
                        unsafe { libc::close(extra) };
                    }
                }
                // SAFETY: `query.out_fds[0]` is a newly exported DMA-BUF fd owned by caller.
                let fd = unsafe { OwnedFd::from_raw_fd(query.out_fds[0]) };
                let stride = if query.out_strides[0] > 0 {
                    query.out_strides[0]
                } else {
                    fallback_stride
                };
                return Some(ExportedDmaBuf {
                    fd,
                    width: fallback_w,
                    height: fallback_h,
                    stride,
                    offset: query.out_offsets[0],
                    fourcc: query.out_fourcc,
                    modifier: query.out_modifier,
                    y0_top: true,
                });
            }
        }

        if let Some(get_info) = self.lib.resource_get_info_ext {
            let mut info = VirglRendererResourceInfoExt::default();
            // SAFETY: `info` is properly initialized with `version = 0`.
            if unsafe { get_info(res_id as c_int, &mut info) } == 0 {
                let w = if info.base.width > 0 {
                    info.base.width
                } else {
                    fallback_w
                };
                let h = if info.base.height > 0 {
                    info.base.height
                } else {
                    fallback_h
                };
                let fourcc = if info.base.drm_fourcc != 0 {
                    info.base.drm_fourcc as u32
                } else {
                    fallback_fourcc
                };
                if info.base.fd >= 0 {
                    // SAFETY: `fcntl(F_DUPFD_CLOEXEC)` duplicates a valid fd.
                    let dup = unsafe { libc::fcntl(info.base.fd, libc::F_DUPFD_CLOEXEC, 0) };
                    if dup >= 0 {
                        // SAFETY: `dup` is a valid newly duplicated fd.
                        let fd = unsafe { OwnedFd::from_raw_fd(dup) };
                        return Some(ExportedDmaBuf {
                            fd,
                            width: w,
                            height: h,
                            stride: info.base.stride.max(fallback_stride),
                            offset: fallback_offset,
                            fourcc,
                            modifier: info.modifiers,
                            // `VIRGL_RESOURCE_Y_0_TOP = 1 << 0`: bit 0 set means row 0 is at top.
                            y0_top: (info.base.flags & 1) != 0,
                        });
                    }
                }
                if info.base.tex_id != 0
                    && let Some(get_tex_fd) = self.lib.get_fd_for_texture2
                {
                    let mut raw_fd = -1;
                    let mut stride = 0;
                    let mut offset = 0;
                    // SAFETY: Valid out pointers.
                    if unsafe {
                        get_tex_fd(info.base.tex_id, &mut raw_fd, &mut stride, &mut offset)
                    } == 0
                        && raw_fd >= 0
                    {
                        // SAFETY: `raw_fd` is a newly exported DMA-BUF fd owned by caller.
                        let fd = unsafe { OwnedFd::from_raw_fd(raw_fd) };
                        return Some(ExportedDmaBuf {
                            fd,
                            width: w,
                            height: h,
                            stride: (stride as u32).max(fallback_stride),
                            offset: offset as u32,
                            fourcc,
                            modifier: info.modifiers,
                            // `VIRGL_RESOURCE_Y_0_TOP = 1 << 0`: bit 0 set means row 0 is at top.
                            y0_top: (info.base.flags & 1) != 0,
                        });
                    }
                }
            }
        }

        if let Some(export_blob) = self.lib.resource_export_blob {
            let mut fd_type = 0u32;
            let mut raw_fd = -1;
            // SAFETY: `fd_type` and `raw_fd` are valid out pointers.
            if unsafe { export_blob(res_id, &mut fd_type, &mut raw_fd) } == 0
                && fd_type == VIRGL_RENDERER_BLOB_FD_TYPE_DMABUF
                && raw_fd >= 0
            {
                // SAFETY: `raw_fd` is a newly exported DMA-BUF fd owned by caller.
                let fd = unsafe { OwnedFd::from_raw_fd(raw_fd) };
                return Some(ExportedDmaBuf {
                    fd,
                    width: fallback_w,
                    height: fallback_h,
                    stride: fallback_stride,
                    offset: fallback_offset,
                    fourcc: fallback_fourcc,
                    modifier: DRM_FORMAT_MOD_INVALID,
                    y0_top: true,
                });
            }
        }

        None
    }
}

impl Drop for VirglInner {
    fn drop(&mut self) {
        self.unregister_all_ctx_poll_fds();
        let cookie_ptr: *mut c_void = (&mut *self.cb_state as *mut CallbackState).cast::<c_void>();
        // SAFETY: Runs on the exact `crucible-virgl-3d` thread that initialized `virglrenderer`.
        unsafe {
            (self.lib.cleanup)(cookie_ptr);
        }
        *VIRGL_ACTIVE_LOCK.lock().unwrap_or_else(|e| e.into_inner()) = false;
    }
}

enum VirglReq {
    PollFences(SyncSender<Vec<RetiredFence>>),
    ContextPoll {
        ctx_id: u32,
        hangup: bool,
        reply: SyncSender<()>,
    },
    Reset(SyncSender<()>),
    FillCaps {
        capset_id: u32,
        version: u32,
        reply: SyncSender<Vec<u8>>,
    },
    ResourceCreate3d {
        args: VirglResourceCreateArgs,
        reply: SyncSender<Result<(), i32>>,
    },
    ResourceUnref {
        res_id: u32,
        reply: SyncSender<()>,
    },
    ResourceAttachIov {
        res_id: u32,
        iovecs_addr: usize,
        num_iovs: usize,
        reply: SyncSender<Result<(), i32>>,
    },
    ResourceDetachIov {
        res_id: u32,
        reply: SyncSender<()>,
    },
    TransferWrite {
        res_id: u32,
        ctx_id: u32,
        level: u32,
        stride: u32,
        layer_stride: u32,
        box_: VirglBox,
        offset: u64,
        reply: SyncSender<Result<(), i32>>,
    },
    TransferRead {
        res_id: u32,
        ctx_id: u32,
        level: u32,
        stride: u32,
        layer_stride: u32,
        box_: VirglBox,
        offset: u64,
        reply: SyncSender<Result<(), i32>>,
    },
    SubmitCmd {
        ctx_id: u32,
        aligned_qwords: Vec<u64>,
        ndw: c_int,
        reply: SyncSender<Result<(), i32>>,
    },
    ContextCreate {
        ctx_id: u32,
        ctx_init: u32,
        name: Vec<u8>,
        reply: SyncSender<Result<(), i32>>,
    },
    ContextDestroy {
        ctx_id: u32,
        reply: SyncSender<()>,
    },
    CtxAttachResource {
        ctx_id: u32,
        res_id: u32,
        reply: SyncSender<()>,
    },
    CtxDetachResource {
        ctx_id: u32,
        res_id: u32,
        reply: SyncSender<()>,
    },
    CreateFence {
        fence_id: u64,
        ctx_id: u32,
        ring_idx: Option<u32>,
        reply: SyncSender<Result<(), i32>>,
    },
    ResourceCreateBlob {
        res_handle: u32,
        ctx_id: u32,
        blob_mem: u32,
        blob_flags: u32,
        blob_id: u64,
        size: u64,
        iovecs_addr: usize,
        num_iovs: u32,
        reply: SyncSender<Result<(), i32>>,
    },
    ResourceMap {
        res_id: u32,
        reply: SyncSender<Result<(usize, u64, u32), i32>>,
    },
    ResourceUnmap {
        res_id: u32,
        reply: SyncSender<Result<(), i32>>,
    },
    GetCursorRgba {
        res_id: u32,
        reply: SyncSender<Option<(u32, u32, Vec<u8>)>>,
    },
    ExportDmaBuf {
        res_id: u32,
        fallback_w: u32,
        fallback_h: u32,
        fallback_fourcc: u32,
        fallback_stride: u32,
        fallback_offset: u32,
        reply: SyncSender<Option<ExportedDmaBuf>>,
    },
    ReadScanoutRgba {
        res_id: u32,
        width: u32,
        height: u32,
        fourcc: u32,
        reply: SyncSender<Option<(u32, u32, Vec<u8>)>>,
    },
    Shutdown,
}

fn run_virgl_thread(mut inner: VirglInner, rx: mpsc::Receiver<VirglReq>) {
    while let Ok(req) = rx.recv() {
        match req {
            VirglReq::Shutdown => break,
            VirglReq::PollFences(reply) => {
                // SAFETY: Running on the dedicated virglrenderer thread.
                unsafe { (inner.lib.poll)() };
                if let Some(ctx_poll) = inner.lib.context_poll {
                    for &ctx_id in inner.ctx_poll_fds.keys() {
                        // SAFETY: `ctx_id` is an active context on this thread.
                        unsafe { ctx_poll(ctx_id) };
                    }
                }
                let fences = std::mem::take(
                    &mut *inner
                        .cb_state
                        .retired_fences
                        .lock()
                        .unwrap_or_else(|e| e.into_inner()),
                );
                let _ = reply.send(fences);
            }
            VirglReq::ContextPoll {
                ctx_id,
                hangup,
                reply,
            } => {
                if inner.ctx_poll_fds.contains_key(&ctx_id) {
                    if hangup {
                        inner.unregister_ctx_poll_fd(ctx_id);
                    }
                    if let Some(ctx_poll) = inner.lib.context_poll {
                        // SAFETY: `ctx_id` is an active context on this thread.
                        unsafe { ctx_poll(ctx_id) };
                    } else {
                        // SAFETY: Running on the dedicated virglrenderer thread.
                        unsafe { (inner.lib.poll)() };
                    }
                }
                let _ = reply.send(());
            }
            VirglReq::Reset(reply) => {
                inner.unregister_all_ctx_poll_fds();
                // SAFETY: Running on the dedicated virglrenderer thread.
                unsafe { (inner.lib.reset)() };
                inner
                    .cb_state
                    .retired_fences
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .clear();
                let _ = reply.send(());
            }
            VirglReq::FillCaps {
                capset_id,
                version,
                reply,
            } => {
                let max_size = inner
                    .capsets
                    .iter()
                    .find(|c| c.id == capset_id)
                    .map_or(0, |c| c.max_size as usize);
                let mut out = vec![0u8; max_size];
                if max_size > 0 {
                    // SAFETY: `out` has `max_size` bytes as reported by `virgl_renderer_get_cap_set`.
                    unsafe {
                        (inner.lib.fill_caps)(
                            capset_id,
                            version,
                            out.as_mut_ptr().cast::<c_void>(),
                        );
                    }
                }
                let _ = reply.send(out);
            }
            VirglReq::ResourceCreate3d { mut args, reply } => {
                // SAFETY: `args` is a valid C struct.
                let rc = unsafe { (inner.lib.resource_create)(&mut args, std::ptr::null_mut(), 0) };
                let _ = reply.send(if rc == 0 { Ok(()) } else { Err(rc) });
            }
            VirglReq::ResourceUnref { res_id, reply } => {
                // SAFETY: Running on the dedicated virglrenderer thread.
                unsafe { (inner.lib.resource_unref)(res_id) };
                let _ = reply.send(());
            }
            VirglReq::ResourceAttachIov {
                res_id,
                iovecs_addr,
                num_iovs,
                reply,
            } => {
                // SAFETY: Caller guarantees `iovecs_addr` points to pinned iovecs until detach/unref.
                let rc = unsafe {
                    (inner.lib.resource_attach_iov)(
                        res_id as c_int,
                        iovecs_addr as *mut libc::iovec,
                        num_iovs as c_int,
                    )
                };
                let _ = reply.send(if rc == 0 { Ok(()) } else { Err(rc) });
            }
            VirglReq::ResourceDetachIov { res_id, reply } => {
                // SAFETY: Passing null output pointers is allowed by `virglrenderer`.
                unsafe {
                    (inner.lib.resource_detach_iov)(
                        res_id as c_int,
                        std::ptr::null_mut(),
                        std::ptr::null_mut(),
                    );
                }
                let _ = reply.send(());
            }
            VirglReq::TransferWrite {
                res_id,
                ctx_id,
                level,
                stride,
                layer_stride,
                mut box_,
                offset,
                reply,
            } => {
                // SAFETY: Uses attached backing iovs.
                let rc = unsafe {
                    (inner.lib.transfer_write_iov)(
                        res_id,
                        ctx_id,
                        level as c_int,
                        stride,
                        layer_stride,
                        &mut box_,
                        offset,
                        std::ptr::null_mut(),
                        0,
                    )
                };
                let _ = reply.send(if rc == 0 { Ok(()) } else { Err(rc) });
            }
            VirglReq::TransferRead {
                res_id,
                ctx_id,
                level,
                stride,
                layer_stride,
                mut box_,
                offset,
                reply,
            } => {
                // SAFETY: Uses attached backing iovs.
                let rc = unsafe {
                    (inner.lib.transfer_read_iov)(
                        res_id,
                        ctx_id,
                        level,
                        stride,
                        layer_stride,
                        &mut box_,
                        offset,
                        std::ptr::null_mut(),
                        0,
                    )
                };
                let _ = reply.send(if rc == 0 { Ok(()) } else { Err(rc) });
            }
            VirglReq::SubmitCmd {
                ctx_id,
                mut aligned_qwords,
                ndw,
                reply,
            } => {
                // SAFETY: `aligned_qwords` is 8-byte aligned and holds `ndw` dwords.
                let rc = unsafe {
                    (inner.lib.submit_cmd)(
                        aligned_qwords.as_mut_ptr().cast::<c_void>(),
                        ctx_id as c_int,
                        ndw,
                    )
                };
                let _ = reply.send(if rc == 0 { Ok(()) } else { Err(rc) });
            }
            VirglReq::ContextCreate {
                ctx_id,
                ctx_init,
                name,
                reply,
            } => {
                let name_ptr = name.as_ptr().cast::<c_char>();
                let nlen = name.len() as u32;
                let rc = if let Some(f) = inner.lib.context_create_with_flags {
                    // SAFETY: `name_ptr` is valid for `nlen` bytes.
                    unsafe { f(ctx_id, ctx_init, nlen, name_ptr) }
                } else {
                    // SAFETY: `name_ptr` is valid for `nlen` bytes.
                    unsafe { (inner.lib.context_create)(ctx_id, nlen, name_ptr) }
                };
                if rc == 0 {
                    inner.register_ctx_poll_fd(ctx_id);
                }
                let _ = reply.send(if rc == 0 { Ok(()) } else { Err(rc) });
            }
            VirglReq::ContextDestroy { ctx_id, reply } => {
                inner.unregister_ctx_poll_fd(ctx_id);
                // SAFETY: Running on the dedicated virglrenderer thread.
                unsafe { (inner.lib.context_destroy)(ctx_id) };
                let _ = reply.send(());
            }
            VirglReq::CtxAttachResource {
                ctx_id,
                res_id,
                reply,
            } => {
                // SAFETY: Running on the dedicated virglrenderer thread.
                unsafe { (inner.lib.ctx_attach_resource)(ctx_id as c_int, res_id as c_int) };
                let _ = reply.send(());
            }
            VirglReq::CtxDetachResource {
                ctx_id,
                res_id,
                reply,
            } => {
                // SAFETY: Running on the dedicated virglrenderer thread.
                unsafe { (inner.lib.ctx_detach_resource)(ctx_id as c_int, res_id as c_int) };
                let _ = reply.send(());
            }
            VirglReq::CreateFence {
                fence_id,
                ctx_id,
                ring_idx,
                reply,
            } => {
                let rc = if let (Some(ring), Some(f)) = (ring_idx, inner.lib.context_create_fence) {
                    // SAFETY: Running on the dedicated virglrenderer thread.
                    unsafe { f(ctx_id, VIRGL_RENDERER_FENCE_FLAG_MERGEABLE, ring, fence_id) }
                } else {
                    // SAFETY: Running on the dedicated virglrenderer thread.
                    unsafe { (inner.lib.create_fence)(fence_id as c_int, ctx_id) }
                };
                let _ = reply.send(if rc == 0 { Ok(()) } else { Err(rc) });
            }
            VirglReq::ResourceCreateBlob {
                res_handle,
                ctx_id,
                blob_mem,
                blob_flags,
                blob_id,
                size,
                iovecs_addr,
                num_iovs,
                reply,
            } => {
                let res = if let Some(f) = inner.lib.resource_create_blob {
                    let args = VirglResourceCreateBlobArgs {
                        res_handle,
                        ctx_id,
                        blob_mem,
                        blob_flags,
                        blob_id,
                        size,
                        iovecs: iovecs_addr as *const libc::iovec,
                        num_iovs,
                    };
                    // SAFETY: Caller upholds `args.iovecs` lifetime if non-null.
                    let rc = unsafe { f(&args) };
                    if rc == 0 { Ok(()) } else { Err(rc) }
                } else {
                    Err(-libc::ENOSYS)
                };
                let _ = reply.send(res);
            }
            VirglReq::ResourceMap { res_id, reply } => {
                let res = if let Some(f_map) = inner.lib.resource_map {
                    let mut ptr: *mut c_void = std::ptr::null_mut();
                    let mut size: u64 = 0;
                    // SAFETY: `ptr` and `size` are valid out pointers.
                    let rc = unsafe { f_map(res_id, &mut ptr, &mut size) };
                    if rc == 0 {
                        let mut map_info = 1u32;
                        if let Some(f_info) = inner.lib.resource_get_map_info {
                            // SAFETY: `map_info` is a valid out pointer.
                            let _ = unsafe { f_info(res_id, &mut map_info) };
                        }
                        Ok((ptr as usize, size, map_info))
                    } else {
                        Err(rc)
                    }
                } else {
                    Err(-libc::ENOSYS)
                };
                let _ = reply.send(res);
            }
            VirglReq::ResourceUnmap { res_id, reply } => {
                let res = if let Some(f) = inner.lib.resource_unmap {
                    // SAFETY: Running on the dedicated virglrenderer thread.
                    let rc = unsafe { f(res_id) };
                    if rc == 0 { Ok(()) } else { Err(rc) }
                } else {
                    Err(-libc::ENOSYS)
                };
                let _ = reply.send(res);
            }
            VirglReq::GetCursorRgba { res_id, reply } => {
                let mut w = 0u32;
                let mut h = 0u32;
                // SAFETY: `w` and `h` are valid out pointers; returned buffer is malloc-allocated.
                let ptr = unsafe { (inner.lib.get_cursor_data)(res_id, &mut w, &mut h) };
                let out = if ptr.is_null() || w == 0 || h == 0 || w > 1024 || h > 1024 {
                    None
                } else if let Some(len) = (w as usize)
                    .checked_mul(h as usize)
                    .and_then(|n| n.checked_mul(4))
                {
                    // SAFETY: `ptr` points to `len` valid bytes of BGRA8 cursor pixels.
                    let bgra = unsafe { std::slice::from_raw_parts(ptr.cast::<u8>(), len) };
                    let mut rgba = vec![0u8; len];
                    let (src_px, _) = bgra.as_chunks::<4>();
                    let (dst_px, _) = rgba.as_chunks_mut::<4>();
                    for (src, dst) in src_px.iter().zip(dst_px.iter_mut()) {
                        *dst = [src[2], src[1], src[0], src[3]];
                    }
                    Some((w, h, rgba))
                } else {
                    None
                };
                if !ptr.is_null() {
                    // SAFETY: `ptr` was allocated by `virgl_renderer_get_cursor_data` via `malloc`.
                    unsafe { libc::free(ptr) };
                }
                let _ = reply.send(out);
            }
            VirglReq::ExportDmaBuf {
                res_id,
                fallback_w,
                fallback_h,
                fallback_fourcc,
                fallback_stride,
                fallback_offset,
                reply,
            } => {
                let out = inner.export_dmabuf(
                    res_id,
                    fallback_w,
                    fallback_h,
                    fallback_fourcc,
                    fallback_stride,
                    fallback_offset,
                );
                let _ = reply.send(out);
            }
            VirglReq::ReadScanoutRgba {
                res_id,
                width,
                height,
                fourcc,
                reply,
            } => {
                let out = read_scanout_rgba_inner(&inner, res_id, width, height, fourcc);
                let _ = reply.send(out);
            }
        }
    }
    drop(inner);
}

fn read_scanout_rgba_inner(
    inner: &VirglInner,
    res_id: u32,
    width: u32,
    height: u32,
    fourcc: u32,
) -> Option<(u32, u32, Vec<u8>)> {
    if width == 0 || height == 0 || width > 8192 || height > 8192 {
        return None;
    }
    let row_bytes = (width as usize).checked_mul(4)?;
    let byte_len = row_bytes.checked_mul(height as usize)?;
    let mut raw = vec![0u8; byte_len];
    let mut iov = libc::iovec {
        iov_base: raw.as_mut_ptr().cast::<c_void>(),
        iov_len: byte_len,
    };
    let mut box_ = VirglBox {
        x: 0,
        y: 0,
        z: 0,
        w: width,
        h: height,
        d: 1,
    };
    // 1. Primary path: ask virglrenderer to read back the 3D resource into our linear buffer.
    // SAFETY: `raw` is exclusively owned and lives for the duration of the synchronous FFI call.
    let rc = unsafe {
        (inner.lib.transfer_read_iov)(res_id, 0, 0, row_bytes as u32, 0, &mut box_, 0, &mut iov, 1)
    };
    if rc == 0 {
        let mut rgba = vec![0u8; byte_len];
        // `virgl_renderer_transfer_read_iov` reads back `B8G8R8A8`/`B8G8R8X8` scanouts
        // in BGRA byte order even when the exported DMA-BUF reports `AB24`. Convert
        // BGRA -> opaque RGBA so CLI screenshots match the live GUI viewport colors.
        let (src_px, _) = raw.as_chunks::<4>();
        let (dst_px, _) = rgba.as_chunks_mut::<4>();
        for (s, d) in src_px.iter().zip(dst_px.iter_mut()) {
            *d = [s[2], s[1], s[0], 0xff];
        }
        return Some((width, height, rgba));
    }

    // 2. Fallback for Venus / GBM blob scanouts: export DMA-BUF and mmap linear planes.
    let dma = inner.export_dmabuf(res_id, width, height, fourcc, row_bytes as u32, 0)?;
    let out_w = width.min(dma.width);
    let out_h = height.min(dma.height);
    let src_stride = dma.stride as usize;
    let map_len = (dma.offset as usize).checked_add(src_stride.checked_mul(out_h as usize)?)?;
    if map_len == 0 || src_stride < (out_w as usize) * 4 {
        return None;
    }
    // SAFETY: `dma.fd` is a valid exported DMA-BUF fd; `map_len` is non-zero.
    let ptr = unsafe {
        libc::mmap(
            std::ptr::null_mut(),
            map_len,
            libc::PROT_READ,
            libc::MAP_SHARED,
            dma.fd.as_raw_fd(),
            0,
        )
    };
    if ptr == libc::MAP_FAILED {
        return None;
    }
    let out_len = (out_w as usize)
        .checked_mul(out_h as usize)?
        .checked_mul(4)?;
    let mut rgba = vec![0u8; out_len];
    // SAFETY: `ptr` is mapped for `map_len` readable bytes.
    let mapped = unsafe { std::slice::from_raw_parts(ptr.cast::<u8>(), map_len) };
    let src = &mapped[dma.offset as usize..];
    convert_fourcc_rows(
        src,
        src_stride,
        &mut rgba,
        out_w as usize,
        out_h as usize,
        dma.fourcc,
        dma.y0_top,
    );
    // SAFETY: `ptr` and `map_len` match the successful `mmap` above.
    unsafe {
        let _ = libc::munmap(ptr, map_len);
    }
    Some((out_w, out_h, rgba))
}

fn convert_fourcc_rows(
    src: &[u8],
    src_stride: usize,
    dst: &mut [u8],
    width: usize,
    height: usize,
    fourcc: u32,
    y0_top: bool,
) {
    const AR24: u32 = u32::from_le_bytes(*b"AR24");
    const XR24: u32 = u32::from_le_bytes(*b"XR24");
    const AB24: u32 = u32::from_le_bytes(*b"AB24");
    const XB24: u32 = u32::from_le_bytes(*b"XB24");

    let row_bytes = width * 4;
    for y in 0..height {
        let src_y = if y0_top { y } else { height - 1 - y };
        let s_off = src_y * src_stride;
        let d_off = y * row_bytes;
        if s_off + row_bytes > src.len() || d_off + row_bytes > dst.len() {
            continue;
        }
        let s_row = &src[s_off..s_off + row_bytes];
        let d_row = &mut dst[d_off..d_off + row_bytes];
        let (s_px, _) = s_row.as_chunks::<4>();
        let (d_px, _) = d_row.as_chunks_mut::<4>();
        match fourcc {
            AB24 | XB24 => {
                for (s, d) in s_px.iter().zip(d_px.iter_mut()) {
                    *d = [s[0], s[1], s[2], 0xff];
                }
            }
            // `AR24` (ARGB8888), `XR24` (XRGB8888), and any fallback 32-bit BGRX format
            _ => {
                let _ = (AR24, XR24);
                for (s, d) in s_px.iter().zip(d_px.iter_mut()) {
                    *d = [s[2], s[1], s[0], 0xff];
                }
            }
        }
    }
}

struct InitResult {
    capsets: Vec<CapsetInfo>,
    poll_fd: Option<RawFd>,
    supports_blob: bool,
    supports_context_init: bool,
    supports_venus: bool,
}

/// Safe, `Send` Rust handle to a live `libvirglrenderer` instance (Virgl2 + Vulkan Venus)
/// confined to its own dedicated EGL thread (`crucible-virgl-3d`) with a zero-idle-CPU
/// per-context fence poll watcher (`crucible-virgl-poll`).
pub struct VirglRenderer {
    tx: mpsc::Sender<VirglReq>,
    thread: Option<JoinHandle<()>>,
    poll_thread: Option<JoinHandle<()>>,
    poll_stop: Arc<EventFd>,
    _ctx_epoll: OwnedFd,
    capsets: Vec<CapsetInfo>,
    poll_fd: Option<RawFd>,
    wake_fd: Arc<EventFd>,
    supports_blob: bool,
    supports_context_init: bool,
    supports_venus: bool,
}

impl VirglRenderer {
    /// Initializes `libvirglrenderer` on a dedicated `crucible-virgl-3d` thread with
    /// automatic multi-tier probing (Virgl2 + Venus + Render Server → Virgl2 + Venus →
    /// Virgl2 + Blobs → Virgl2 minimal).
    ///
    /// Returns `None` if `libvirglrenderer.so.1` or a host DRM render node is unavailable.
    pub fn try_init(wake_fd: Arc<EventFd>) -> Option<Self> {
        Self::try_init_with_options(wake_fd, true)
    }

    /// Initializes `libvirglrenderer` with explicit control over whether Vulkan Venus
    /// tiers are attempted (`allow_venus = false` forces Virgl2/OpenGL-only).
    pub fn try_init_with_options(wake_fd: Arc<EventFd>, allow_venus: bool) -> Option<Self> {
        let lib = VirglLib::load()?;
        // SAFETY: `epoll_create1(EPOLL_CLOEXEC)` is a standard Linux syscall.
        let raw_ep = unsafe { libc::epoll_create1(libc::EPOLL_CLOEXEC) };
        if raw_ep < 0 {
            return None;
        }
        // SAFETY: `raw_ep` is a valid newly created epoll fd.
        let ctx_epoll = unsafe { OwnedFd::from_raw_fd(raw_ep) };
        let poll_stop = Arc::new(EventFd::new(libc::EFD_NONBLOCK).ok()?);
        let mut stop_ev = libc::epoll_event {
            events: libc::EPOLLIN as u32,
            u64: EPOLL_TOKEN_STOP,
        };
        // SAFETY: `ctx_epoll` and `poll_stop` are valid open fds.
        if unsafe {
            libc::epoll_ctl(
                ctx_epoll.as_raw_fd(),
                libc::EPOLL_CTL_ADD,
                poll_stop.as_raw_fd(),
                &mut stop_ev,
            )
        } < 0
        {
            return None;
        }

        {
            let mut active = VIRGL_ACTIVE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
            if *active {
                return None;
            }
            *active = true;
        }

        let (req_tx, req_rx) = mpsc::channel::<VirglReq>();
        let (init_tx, init_rx) = mpsc::sync_channel::<Option<InitResult>>(1);
        let wake_clone = Arc::clone(&wake_fd);
        let ep_raw = ctx_epoll.as_raw_fd();

        let handle = thread::Builder::new()
            .name("crucible-virgl-3d".into())
            .spawn(
                move || match VirglInner::init(lib, wake_clone, ep_raw, allow_venus) {
                    Some((
                        inner,
                        poll_fd,
                        supports_blob,
                        supports_context_init,
                        supports_venus,
                    )) => {
                        let res = InitResult {
                            capsets: inner.capsets.clone(),
                            poll_fd,
                            supports_blob,
                            supports_context_init,
                            supports_venus,
                        };
                        let _ = init_tx.send(Some(res));
                        run_virgl_thread(inner, req_rx);
                    }
                    None => {
                        *VIRGL_ACTIVE_LOCK.lock().unwrap_or_else(|e| e.into_inner()) = false;
                        let _ = init_tx.send(None);
                    }
                },
            )
            .ok()?;

        let Ok(Some(init)) = init_rx.recv() else {
            let _ = handle.join();
            return None;
        };

        let poll_tx = req_tx.clone();
        let poll_thread = thread::Builder::new()
            .name("crucible-virgl-poll".into())
            .spawn(move || {
                let mut events = [libc::epoll_event { events: 0, u64: 0 }; 16];
                loop {
                    // SAFETY: `ep_raw` stays open until `poll_thread` is joined in `Drop`.
                    let n = unsafe {
                        libc::epoll_wait(ep_raw, events.as_mut_ptr(), events.len() as i32, -1)
                    };
                    if n < 0 {
                        let err = std::io::Error::last_os_error();
                        if err.raw_os_error() == Some(libc::EINTR) {
                            continue;
                        }
                        break;
                    }
                    for ev in &events[..n as usize] {
                        if ev.u64 == EPOLL_TOKEN_STOP {
                            return;
                        }
                        let ctx_id = ev.u64 as u32;
                        let hangup = (ev.events & (libc::EPOLLHUP | libc::EPOLLERR) as u32) != 0;
                        let (reply, rx) = mpsc::sync_channel(1);
                        if poll_tx
                            .send(VirglReq::ContextPoll {
                                ctx_id,
                                hangup,
                                reply,
                            })
                            .is_err()
                        {
                            return;
                        }
                        let _ = rx.recv();
                    }
                }
            })
            .ok();

        Some(Self {
            tx: req_tx,
            thread: Some(handle),
            poll_thread,
            poll_stop,
            _ctx_epoll: ctx_epoll,
            capsets: init.capsets,
            poll_fd: init.poll_fd,
            wake_fd,
            supports_blob: init.supports_blob,
            supports_context_init: init.supports_context_init,
            supports_venus: init.supports_venus,
        })
    }

    pub fn capsets(&self) -> &[CapsetInfo] {
        &self.capsets
    }

    pub fn supports_blob(&self) -> bool {
        self.supports_blob
    }

    pub fn supports_context_init(&self) -> bool {
        self.supports_context_init
    }

    pub fn supports_venus(&self) -> bool {
        self.supports_venus
    }

    /// Returns the pollable fd from `virglrenderer` (if >= 0) for 0% idle CPU epoll waiting.
    pub fn poll_fd(&self) -> Option<RawFd> {
        self.poll_fd
    }

    /// Polls `virglrenderer` for retired GPU fences and drains all newly completed fences.
    pub fn poll_fences(&self) -> Vec<RetiredFence> {
        let (reply, rx) = mpsc::sync_channel(1);
        if self.tx.send(VirglReq::PollFences(reply)).is_ok() {
            rx.recv().unwrap_or_default()
        } else {
            Vec::new()
        }
    }

    pub fn reset(&self) {
        let (reply, rx) = mpsc::sync_channel(1);
        if self.tx.send(VirglReq::Reset(reply)).is_ok() {
            let _ = rx.recv();
        }
    }

    pub fn fill_caps(&self, capset_id: u32, version: u32) -> Vec<u8> {
        let (reply, rx) = mpsc::sync_channel(1);
        if self
            .tx
            .send(VirglReq::FillCaps {
                capset_id,
                version,
                reply,
            })
            .is_ok()
        {
            rx.recv().unwrap_or_default()
        } else {
            Vec::new()
        }
    }

    pub fn resource_create_3d(&self, args: VirglResourceCreateArgs) -> Result<(), i32> {
        let (reply, rx) = mpsc::sync_channel(1);
        self.tx
            .send(VirglReq::ResourceCreate3d { args, reply })
            .map_err(|_| -libc::EIO)?;
        rx.recv().unwrap_or(Err(-libc::EIO))
    }

    pub fn resource_unref(&self, res_id: u32) {
        let (reply, rx) = mpsc::sync_channel(1);
        if self
            .tx
            .send(VirglReq::ResourceUnref { res_id, reply })
            .is_ok()
        {
            let _ = rx.recv();
        }
    }

    /// Attaches host-mapped guest RAM iovecs to `res_id`.
    ///
    /// # Safety
    /// Caller must ensure `iovecs` and the underlying guest memory remain valid until
    /// [`Self::resource_detach_iov`] or [`Self::resource_unref`] is called.
    pub unsafe fn resource_attach_iov(
        &self,
        res_id: u32,
        iovecs: *mut libc::iovec,
        num_iovs: usize,
    ) -> Result<(), i32> {
        let (reply, rx) = mpsc::sync_channel(1);
        self.tx
            .send(VirglReq::ResourceAttachIov {
                res_id,
                iovecs_addr: iovecs as usize,
                num_iovs,
                reply,
            })
            .map_err(|_| -libc::EIO)?;
        rx.recv().unwrap_or(Err(-libc::EIO))
    }

    pub fn resource_detach_iov(&self, res_id: u32) {
        let (reply, rx) = mpsc::sync_channel(1);
        if self
            .tx
            .send(VirglReq::ResourceDetachIov { res_id, reply })
            .is_ok()
        {
            let _ = rx.recv();
        }
    }

    #[allow(
        clippy::too_many_arguments,
        reason = "matches virgl_renderer_transfer_write_iov C ABI"
    )]
    pub fn transfer_to_host_3d(
        &self,
        res_id: u32,
        ctx_id: u32,
        level: u32,
        stride: u32,
        layer_stride: u32,
        box_: VirglBox,
        offset: u64,
    ) -> Result<(), i32> {
        let (reply, rx) = mpsc::sync_channel(1);
        self.tx
            .send(VirglReq::TransferWrite {
                res_id,
                ctx_id,
                level,
                stride,
                layer_stride,
                box_,
                offset,
                reply,
            })
            .map_err(|_| -libc::EIO)?;
        rx.recv().unwrap_or(Err(-libc::EIO))
    }

    #[allow(
        clippy::too_many_arguments,
        reason = "matches virgl_renderer_transfer_read_iov C ABI"
    )]
    pub fn transfer_from_host_3d(
        &self,
        res_id: u32,
        ctx_id: u32,
        level: u32,
        stride: u32,
        layer_stride: u32,
        box_: VirglBox,
        offset: u64,
    ) -> Result<(), i32> {
        let (reply, rx) = mpsc::sync_channel(1);
        self.tx
            .send(VirglReq::TransferRead {
                res_id,
                ctx_id,
                level,
                stride,
                layer_stride,
                box_,
                offset,
                reply,
            })
            .map_err(|_| -libc::EIO)?;
        rx.recv().unwrap_or(Err(-libc::EIO))
    }

    pub fn submit_cmd(&self, ctx_id: u32, cmd: &[u8]) -> Result<(), i32> {
        if cmd.len() < 4 || !cmd.len().is_multiple_of(4) {
            return Err(-libc::EINVAL);
        }
        let qwords = cmd.len().div_ceil(8);
        let mut aligned = vec![0u64; qwords];
        // SAFETY: `aligned` has `qwords * 8 >= cmd.len()` bytes of writable memory.
        unsafe {
            std::ptr::copy_nonoverlapping(
                cmd.as_ptr(),
                aligned.as_mut_ptr().cast::<u8>(),
                cmd.len(),
            );
        }
        let ndw = (cmd.len() / 4) as c_int;
        let (reply, rx) = mpsc::sync_channel(1);
        self.tx
            .send(VirglReq::SubmitCmd {
                ctx_id,
                aligned_qwords: aligned,
                ndw,
                reply,
            })
            .map_err(|_| -libc::EIO)?;
        rx.recv().unwrap_or(Err(-libc::EIO))
    }

    pub fn context_create(&self, ctx_id: u32, ctx_init: u32, name: &[u8]) -> Result<(), i32> {
        let (reply, rx) = mpsc::sync_channel(1);
        self.tx
            .send(VirglReq::ContextCreate {
                ctx_id,
                ctx_init,
                name: name.to_vec(),
                reply,
            })
            .map_err(|_| -libc::EIO)?;
        rx.recv().unwrap_or(Err(-libc::EIO))
    }

    pub fn context_destroy(&self, ctx_id: u32) {
        let (reply, rx) = mpsc::sync_channel(1);
        if self
            .tx
            .send(VirglReq::ContextDestroy { ctx_id, reply })
            .is_ok()
        {
            let _ = rx.recv();
        }
    }

    pub fn ctx_attach_resource(&self, ctx_id: u32, res_id: u32) {
        let (reply, rx) = mpsc::sync_channel(1);
        if self
            .tx
            .send(VirglReq::CtxAttachResource {
                ctx_id,
                res_id,
                reply,
            })
            .is_ok()
        {
            let _ = rx.recv();
        }
    }

    pub fn ctx_detach_resource(&self, ctx_id: u32, res_id: u32) {
        let (reply, rx) = mpsc::sync_channel(1);
        if self
            .tx
            .send(VirglReq::CtxDetachResource {
                ctx_id,
                res_id,
                reply,
            })
            .is_ok()
        {
            let _ = rx.recv();
        }
    }

    pub fn create_fence(
        &self,
        fence_id: u64,
        ctx_id: u32,
        ring_idx: Option<u32>,
    ) -> Result<(), i32> {
        let (reply, rx) = mpsc::sync_channel(1);
        self.tx
            .send(VirglReq::CreateFence {
                fence_id,
                ctx_id,
                ring_idx,
                reply,
            })
            .map_err(|_| -libc::EIO)?;
        rx.recv().unwrap_or(Err(-libc::EIO))
    }

    /// Creates a VirtIO-GPU `RESOURCE_BLOB` (host-visible Vulkan/Virgl memory or guest-backed blob).
    ///
    /// # Safety
    /// If `args.num_iovs > 0`, `args.iovecs` must remain valid until the resource is unreferenced.
    pub unsafe fn resource_create_blob(
        &self,
        args: &VirglResourceCreateBlobArgs,
    ) -> Result<(), i32> {
        let (reply, rx) = mpsc::sync_channel(1);
        self.tx
            .send(VirglReq::ResourceCreateBlob {
                res_handle: args.res_handle,
                ctx_id: args.ctx_id,
                blob_mem: args.blob_mem,
                blob_flags: args.blob_flags,
                blob_id: args.blob_id,
                size: args.size,
                iovecs_addr: args.iovecs as usize,
                num_iovs: args.num_iovs,
                reply,
            })
            .map_err(|_| -libc::EIO)?;
        rx.recv().unwrap_or(Err(-libc::EIO))
    }

    /// Maps a mappable host blob resource into this process's virtual address space, returning
    /// `(host_ptr, size_bytes, map_info)`.
    pub fn resource_map(&self, res_id: u32) -> Result<(*mut c_void, u64, u32), i32> {
        let (reply, rx) = mpsc::sync_channel(1);
        self.tx
            .send(VirglReq::ResourceMap { res_id, reply })
            .map_err(|_| -libc::EIO)?;
        rx.recv()
            .unwrap_or(Err(-libc::EIO))
            .map(|(addr, size, info)| (addr as *mut c_void, size, info))
    }

    pub fn resource_unmap(&self, res_id: u32) -> Result<(), i32> {
        let (reply, rx) = mpsc::sync_channel(1);
        self.tx
            .send(VirglReq::ResourceUnmap { res_id, reply })
            .map_err(|_| -libc::EIO)?;
        rx.recv().unwrap_or(Err(-libc::EIO))
    }

    /// Reads tightly packed BGRA/RGBA cursor pixels for a 3D cursor resource.
    pub fn get_cursor_rgba(&self, res_id: u32) -> Option<(u32, u32, Vec<u8>)> {
        let (reply, rx) = mpsc::sync_channel(1);
        self.tx
            .send(VirglReq::GetCursorRgba { res_id, reply })
            .ok()?;
        rx.recv().ok().flatten()
    }

    /// Exports a 3D or blob resource as a zero-copy Linux DMA-BUF (`OwnedFd` + DRM metadata).
    pub fn export_dmabuf(
        &self,
        res_id: u32,
        fallback_w: u32,
        fallback_h: u32,
        fallback_fourcc: u32,
        fallback_stride: u32,
        fallback_offset: u32,
    ) -> Option<ExportedDmaBuf> {
        let (reply, rx) = mpsc::sync_channel(1);
        self.tx
            .send(VirglReq::ExportDmaBuf {
                res_id,
                fallback_w,
                fallback_h,
                fallback_fourcc,
                fallback_stride,
                fallback_offset,
                reply,
            })
            .ok()?;
        rx.recv().ok().flatten()
    }

    pub fn wake_fd_raw(&self) -> RawFd {
        self.wake_fd.as_raw_fd()
    }

    /// Returns a lightweight cloneable handle for on-demand 3D scanout screenshot readback.
    pub fn readback_handle(&self) -> VirglReadbackHandle {
        VirglReadbackHandle {
            tx: self.tx.clone(),
        }
    }
}

/// Thread-safe handle allowing on-demand RGBA screenshot readback from the `virglrenderer` thread.
#[derive(Clone)]
pub struct VirglReadbackHandle {
    tx: mpsc::Sender<VirglReq>,
}

impl VirglReadbackHandle {
    pub fn read_scanout_rgba(
        &self,
        res_id: u32,
        width: u32,
        height: u32,
        fourcc: u32,
    ) -> Option<(u32, u32, Vec<u8>)> {
        let (reply, rx) = mpsc::sync_channel(1);
        self.tx
            .send(VirglReq::ReadScanoutRgba {
                res_id,
                width,
                height,
                fourcc,
                reply,
            })
            .ok()?;
        rx.recv().ok().flatten()
    }
}

impl Drop for VirglRenderer {
    fn drop(&mut self) {
        let _ = self.poll_stop.write(1);
        if let Some(h) = self.poll_thread.take() {
            let _ = h.join();
        }
        let _ = self.tx.send(VirglReq::Shutdown);
        if let Some(h) = self.thread.take() {
            let _ = h.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn virglrenderer_initializes_and_reports_3d_capsets_when_available() {
        let wake = Arc::new(EventFd::new(libc::EFD_NONBLOCK).expect("eventfd"));
        let Some(virgl) = VirglRenderer::try_init(wake) else {
            // Headless CI without libvirglrenderer or /dev/dri/renderD128: skip gracefully.
            return;
        };
        let caps = virgl.capsets();
        assert!(
            !caps.is_empty(),
            "expected at least one 3D capset (VIRGL/VIRGL2/VENUS)"
        );
        for cap in caps {
            let data = virgl.fill_caps(cap.id, cap.max_version);
            assert_eq!(data.len(), cap.max_size as usize);
        }

        // Verify cross-thread safety: send `virgl` to another thread and create/export a 3D DMA-BUF.
        let handle = thread::spawn(move || {
            let args = VirglResourceCreateArgs {
                handle: 1,
                target: 2, // PIPE_TEXTURE_2D
                format: 2, // VIRGL_FORMAT_B8G8R8X8_UNORM
                bind: (1 << 1) | (1 << 3) | (1 << 18) | (1 << 20),
                width: 256,
                height: 256,
                depth: 1,
                array_size: 1,
                last_level: 0,
                nr_samples: 0,
                flags: 0,
            };
            assert!(virgl.resource_create_3d(args).is_ok());
            let dmabuf = virgl
                .export_dmabuf(1, 256, 256, u32::from_le_bytes(*b"XR24"), 256 * 4, 0)
                .expect("export 3D scanout as DMA-BUF from another thread");
            assert_eq!((dmabuf.width, dmabuf.height), (256, 256));
            assert!(dmabuf.stride >= 256 * 4);
            assert!(dmabuf.fourcc != 0);

            // Verify fence creation & retirement completes promptly.
            assert!(virgl.create_fence(42, 0, None).is_ok());
            let mut retired = Vec::new();
            for _ in 0..50 {
                retired.extend(virgl.poll_fences());
                if retired.iter().any(|f| f.fence_id >= 42) {
                    break;
                }
                let mut pfd = libc::pollfd {
                    fd: virgl.poll_fd().unwrap_or_else(|| virgl.wake_fd_raw()),
                    events: libc::POLLIN,
                    revents: 0,
                };
                // SAFETY: `pfd` points to a single initialized `pollfd` struct with a valid fd.
                let _ = unsafe { libc::poll(&mut pfd, 1, 20) };
            }
            assert!(
                retired.iter().any(|f| f.fence_id >= 42),
                "expected fence 42 to retire; poll_fd={:?}, retired={retired:?}",
                virgl.poll_fd()
            );
            // Verify Venus per-context fence creation & retirement completes promptly when supported.
            if virgl.supports_venus() {
                assert!(virgl.context_create(5, CAPSET_VENUS, b"venus-test").is_ok());
                assert!(virgl.create_fence(381, 5, Some(0)).is_ok());
                let mut v_retired = Vec::new();
                for _ in 0..50 {
                    v_retired.extend(virgl.poll_fences());
                    if v_retired
                        .iter()
                        .any(|f| f.ctx_id == 5 && f.ring_idx == 0 && f.fence_id >= 381)
                    {
                        break;
                    }
                    let mut pfd = libc::pollfd {
                        fd: virgl.wake_fd_raw(),
                        events: libc::POLLIN,
                        revents: 0,
                    };
                    // SAFETY: `pfd` points to a single initialized `pollfd` struct with a valid fd.
                    let _ = unsafe { libc::poll(&mut pfd, 1, 20) };
                }
                assert!(
                    v_retired
                        .iter()
                        .any(|f| f.ctx_id == 5 && f.ring_idx == 0 && f.fence_id >= 381),
                    "expected Venus context fence 381 to retire; v_retired={v_retired:?}",
                );
                virgl.context_destroy(5);
            }

            virgl.resource_unref(1);
        });
        handle.join().expect("cross-thread virgl test passed");
    }
}

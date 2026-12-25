//! Dynamic `libvirglrenderer.so.1` 3D backend for `virtio-gpu` (Virgl2 OpenGL + Vulkan Venus).
//!
//! Loaded at runtime via `dlopen` so Crucible builds with zero `-devel` packages and
//! gracefully degrades to 2D scanout when `libvirglrenderer` or a host DRM render node
//! is unavailable.

#![allow(
    unsafe_code,
    reason = "Audited dynamic FFI bindings to libvirglrenderer.so.1 for Virgl2/Venus 3D acceleration"
)]

use std::ffi::{CStr, CString, c_char, c_int, c_uint, c_void};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock};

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
const VIRGL_RENDERER_RENDER_SERVER: c_int = 1 << 9;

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
        // Fallback: scan `/nix/store/*-virglrenderer-*/lib/libvirglrenderer.so.1` so
        // Nix-packaged virglrenderer works out of the box on atomic/immutable Linux hosts.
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
    // SAFETY: `cookie` points to the heap-pinned `CallbackState` owned by `VirglRenderer`.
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
    // SAFETY: `cookie` points to the heap-pinned `CallbackState` owned by `VirglRenderer`.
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
    candidates.push("/dev/dri/renderD128".to_owned());
    candidates.push("/dev/dri/renderD129".to_owned());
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

/// Safe Rust wrapper around a live `libvirglrenderer` instance (Virgl2 + Vulkan Venus).
pub struct VirglRenderer {
    lib: &'static VirglLib,
    // Heap-pinned callback state; address stays valid until `virgl_renderer_cleanup` completes.
    cb_state: Box<CallbackState>,
    _callbacks: Box<VirglRendererCallbacks>,
    capsets: Vec<CapsetInfo>,
    supports_blob: bool,
    supports_context_init: bool,
    supports_venus: bool,
}

// SAFETY: `VirglRenderer` is owned exclusively inside `VirtioGpu` under `VirtioPciDevice`'s mutex.
unsafe impl Send for VirglRenderer {}

/// Configures host `GBM_BACKENDS_PATH` and `LIBGL_DRIVERS_PATH` when running on a
/// non-NixOS Linux host (e.g., Fedora/Ubuntu/Arch) with Nix-packaged `virglrenderer`,
/// where Nix's `libgbm` otherwise defaults to `/run/opengl-driver/lib/gbm`.
///
/// Safe to call early at process startup (e.g., `vmm-worker` entry) before spawning threads.
pub fn ensure_host_graphics_env() {
    if std::path::Path::new("/run/opengl-driver/lib/gbm").exists() {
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
}

impl VirglRenderer {
    /// Initializes `libvirglrenderer` with automatic multi-tier probing:
    /// 1. Virgl2 + Vulkan Venus + Render Server + External Blobs
    /// 2. Virgl2 + Vulkan Venus + External Blobs (in-process)
    /// 3. Virgl2 + External Blobs (OpenGL only)
    /// 4. Virgl2 minimal
    ///
    /// Returns `None` if `libvirglrenderer.so.1` or a host DRM render node is unavailable.
    pub fn try_init(wake_fd: Arc<EventFd>) -> Option<Self> {
        ensure_host_graphics_env();
        let lib = VirglLib::load()?;
        {
            let mut active = VIRGL_ACTIVE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
            if *active {
                return None;
            }
            *active = true;
        }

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
        let tiers = [
            base_flags
                | VIRGL_RENDERER_USE_EXTERNAL_BLOB
                | VIRGL_RENDERER_VENUS
                | VIRGL_RENDERER_RENDER_SERVER,
            base_flags | VIRGL_RENDERER_USE_EXTERNAL_BLOB | VIRGL_RENDERER_VENUS,
            base_flags | VIRGL_RENDERER_USE_EXTERNAL_BLOB,
            base_flags,
        ];

        let mut init_flags = None;
        for flags in tiers {
            // SAFETY: `cookie_ptr` and `callbacks` remain heap-pinned for the lifetime of `VirglRenderer`.
            let rc = unsafe { (lib.init)(cookie_ptr, flags, &mut *callbacks) };
            if rc == 0 {
                init_flags = Some(flags);
                break;
            }
        }

        let Some(flags) = init_flags else {
            *VIRGL_ACTIVE_LOCK.lock().unwrap_or_else(|e| e.into_inner()) = false;
            return None;
        };

        let mut capsets = Vec::new();
        for cap_id in [CAPSET_VIRGL, CAPSET_VIRGL2, CAPSET_VENUS] {
            let mut max_ver = 0u32;
            let mut max_size = 0u32;
            // SAFETY: `virgl_renderer_init` succeeded; `max_ver` and `max_size` are valid out pointers.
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

        let supports_venus =
            (flags & VIRGL_RENDERER_VENUS) != 0 && capsets.iter().any(|c| c.id == CAPSET_VENUS);
        let supports_blob = lib.resource_create_blob.is_some()
            && lib.resource_map.is_some()
            && lib.resource_unmap.is_some();
        let supports_context_init =
            lib.context_create_with_flags.is_some() && lib.context_create_fence.is_some();

        Some(Self {
            lib,
            cb_state,
            _callbacks: callbacks,
            capsets,
            supports_blob,
            supports_context_init,
            supports_venus,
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
        // SAFETY: `virglrenderer` is initialized.
        let fd = unsafe { (self.lib.get_poll_fd)() };
        (fd >= 0).then_some(fd)
    }

    /// Polls `virglrenderer` for retired GPU fences and drains all newly completed fences.
    pub fn poll_fences(&self) -> Vec<RetiredFence> {
        // SAFETY: `virglrenderer` is initialized.
        unsafe {
            (self.lib.poll)();
        }
        let mut q = self
            .cb_state
            .retired_fences
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        std::mem::take(&mut *q)
    }

    pub fn reset(&self) {
        // SAFETY: `virglrenderer` is initialized.
        unsafe {
            (self.lib.reset)();
        }
        self.cb_state
            .retired_fences
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
    }

    pub fn fill_caps(&self, capset_id: u32, version: u32) -> Vec<u8> {
        let max_size = self
            .capsets
            .iter()
            .find(|c| c.id == capset_id)
            .map_or(0, |c| c.max_size as usize);
        if max_size == 0 {
            return Vec::new();
        }
        let mut out = vec![0u8; max_size];
        // SAFETY: `out` has `max_size` bytes as reported by `virgl_renderer_get_cap_set`.
        unsafe {
            (self.lib.fill_caps)(capset_id, version, out.as_mut_ptr().cast::<c_void>());
        }
        out
    }

    pub fn resource_create_3d(&self, mut args: VirglResourceCreateArgs) -> Result<(), i32> {
        // SAFETY: `args` is a valid C struct; passing null iovs with 0 count is valid.
        let rc = unsafe { (self.lib.resource_create)(&mut args, std::ptr::null_mut(), 0) };
        if rc == 0 { Ok(()) } else { Err(rc) }
    }

    pub fn resource_unref(&self, res_id: u32) {
        // SAFETY: `virglrenderer` is initialized.
        unsafe {
            (self.lib.resource_unref)(res_id);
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
        // SAFETY: Caller guarantees `iovecs` remains valid until detached.
        let rc =
            unsafe { (self.lib.resource_attach_iov)(res_id as c_int, iovecs, num_iovs as c_int) };
        if rc == 0 { Ok(()) } else { Err(rc) }
    }

    pub fn resource_detach_iov(&self, res_id: u32) {
        // SAFETY: Passing null output pointers is explicitly allowed by `virglrenderer`.
        unsafe {
            (self.lib.resource_detach_iov)(
                res_id as c_int,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
            );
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
        mut box_: VirglBox,
        offset: u64,
    ) -> Result<(), i32> {
        // SAFETY: Passing null iovec with 0 count uses the resource's attached backing iovs.
        let rc = unsafe {
            (self.lib.transfer_write_iov)(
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
        if rc == 0 { Ok(()) } else { Err(rc) }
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
        mut box_: VirglBox,
        offset: u64,
    ) -> Result<(), i32> {
        // SAFETY: Passing null iovec with 0 count uses the resource's attached backing iovs.
        let rc = unsafe {
            (self.lib.transfer_read_iov)(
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
        if rc == 0 { Ok(()) } else { Err(rc) }
    }

    pub fn submit_cmd(&self, ctx_id: u32, cmd: &[u8]) -> Result<(), i32> {
        if cmd.len() < 4 || !cmd.len().is_multiple_of(4) {
            return Err(-libc::EINVAL);
        }
        // Copy into an 8-byte aligned `Vec<u64>` buffer to satisfy virglrenderer's alignment
        // requirement (4-byte minimum, 8-byte optimal for Venus zero-copy).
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
        // SAFETY: `aligned` is 8-byte aligned and contains `ndw` 32-bit words.
        let rc = unsafe {
            (self.lib.submit_cmd)(aligned.as_mut_ptr().cast::<c_void>(), ctx_id as c_int, ndw)
        };
        if rc == 0 { Ok(()) } else { Err(rc) }
    }

    pub fn context_create(&self, ctx_id: u32, ctx_init: u32, name: &[u8]) -> Result<(), i32> {
        let name_ptr = name.as_ptr().cast::<c_char>();
        let nlen = name.len() as u32;
        let rc = if let Some(f) = self.lib.context_create_with_flags {
            // SAFETY: `name_ptr` is valid for `nlen` bytes.
            unsafe { f(ctx_id, ctx_init, nlen, name_ptr) }
        } else {
            // SAFETY: `name_ptr` is valid for `nlen` bytes.
            unsafe { (self.lib.context_create)(ctx_id, nlen, name_ptr) }
        };
        if rc == 0 { Ok(()) } else { Err(rc) }
    }

    pub fn context_destroy(&self, ctx_id: u32) {
        // SAFETY: `virglrenderer` is initialized.
        unsafe {
            (self.lib.context_destroy)(ctx_id);
        }
    }

    pub fn ctx_attach_resource(&self, ctx_id: u32, res_id: u32) {
        // SAFETY: `virglrenderer` is initialized.
        unsafe {
            (self.lib.ctx_attach_resource)(ctx_id as c_int, res_id as c_int);
        }
    }

    pub fn ctx_detach_resource(&self, ctx_id: u32, res_id: u32) {
        // SAFETY: `virglrenderer` is initialized.
        unsafe {
            (self.lib.ctx_detach_resource)(ctx_id as c_int, res_id as c_int);
        }
    }

    pub fn create_fence(
        &self,
        fence_id: u64,
        ctx_id: u32,
        ring_idx: Option<u32>,
    ) -> Result<(), i32> {
        let rc = if let (Some(ring), Some(f)) = (ring_idx, self.lib.context_create_fence) {
            // SAFETY: `virglrenderer` is initialized.
            unsafe { f(ctx_id, VIRGL_RENDERER_FENCE_FLAG_MERGEABLE, ring, fence_id) }
        } else {
            // SAFETY: `virglrenderer` is initialized.
            unsafe { (self.lib.create_fence)(fence_id as c_int, ctx_id) }
        };
        if rc == 0 { Ok(()) } else { Err(rc) }
    }

    /// Creates a VirtIO-GPU `RESOURCE_BLOB` (host-visible Vulkan/Virgl memory or guest-backed blob).
    ///
    /// # Safety
    /// If `args.num_iovs > 0`, `args.iovecs` must remain valid until the resource is unreferenced.
    pub unsafe fn resource_create_blob(
        &self,
        args: &VirglResourceCreateBlobArgs,
    ) -> Result<(), i32> {
        let Some(f) = self.lib.resource_create_blob else {
            return Err(-libc::ENOSYS);
        };
        // SAFETY: Caller upholds `args.iovecs` lifetime if non-null.
        let rc = unsafe { f(args) };
        if rc == 0 { Ok(()) } else { Err(rc) }
    }

    /// Maps a mappable host blob resource into this process's virtual address space, returning
    /// `(host_ptr, size_bytes, map_info)`.
    pub fn resource_map(&self, res_id: u32) -> Result<(*mut c_void, u64, u32), i32> {
        let Some(f_map) = self.lib.resource_map else {
            return Err(-libc::ENOSYS);
        };
        let mut ptr: *mut c_void = std::ptr::null_mut();
        let mut size: u64 = 0;
        // SAFETY: `ptr` and `size` are valid out pointers.
        let rc = unsafe { f_map(res_id, &mut ptr, &mut size) };
        if rc != 0 {
            return Err(rc);
        }
        let mut map_info = 1u32; // VIRGL_RENDERER_MAP_CACHE_CACHED default
        if let Some(f_info) = self.lib.resource_get_map_info {
            // SAFETY: `map_info` is a valid out pointer.
            let _ = unsafe { f_info(res_id, &mut map_info) };
        }
        Ok((ptr, size, map_info))
    }

    pub fn resource_unmap(&self, res_id: u32) -> Result<(), i32> {
        let Some(f) = self.lib.resource_unmap else {
            return Err(-libc::ENOSYS);
        };
        // SAFETY: `virglrenderer` is initialized.
        let rc = unsafe { f(res_id) };
        if rc == 0 { Ok(()) } else { Err(rc) }
    }

    /// Reads tightly packed BGRA/RGBA cursor pixels for a 3D cursor resource.
    pub fn get_cursor_rgba(&self, res_id: u32) -> Option<(u32, u32, Vec<u8>)> {
        let mut w = 0u32;
        let mut h = 0u32;
        // SAFETY: `w` and `h` are valid out pointers; returned buffer is malloc-allocated.
        let ptr = unsafe { (self.lib.get_cursor_data)(res_id, &mut w, &mut h) };
        if ptr.is_null() || w == 0 || h == 0 || w > 1024 || h > 1024 {
            if !ptr.is_null() {
                // SAFETY: `ptr` was allocated by `virgl_renderer_get_cursor_data` via `malloc`.
                unsafe { libc::free(ptr) };
            }
            return None;
        }
        let len = (w as usize).checked_mul(h as usize)?.checked_mul(4)?;
        // SAFETY: `ptr` points to `len` valid bytes of BGRA8 cursor pixels.
        let bgra = unsafe { std::slice::from_raw_parts(ptr.cast::<u8>(), len) };
        let mut rgba = vec![0u8; len];
        let (src_px, _) = bgra.as_chunks::<4>();
        let (dst_px, _) = rgba.as_chunks_mut::<4>();
        for (src, dst) in src_px.iter().zip(dst_px.iter_mut()) {
            *dst = [src[2], src[1], src[0], src[3]];
        }
        // SAFETY: `ptr` was allocated by `virgl_renderer_get_cursor_data` via `malloc`.
        unsafe { libc::free(ptr) };
        Some((w, h, rgba))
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
        // 1. Prefer `virgl_renderer_execute(EXPORT_QUERY)` (works for both Virgl2 and Venus).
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
                // Close any extra unused plane fds so we never leak descriptors.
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

        // 2. Fallback: `virgl_renderer_resource_get_info_ext` + `get_fd_for_texture2` (Virgl2).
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
                    // `info.base.fd` is owned by virglrenderer; duplicate it.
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
                            y0_top: (info.base.flags & 1) == 0,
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
                            y0_top: (info.base.flags & 1) == 0,
                        });
                    }
                }
            }
        }

        // 3. Fallback: `virgl_renderer_resource_export_blob` (Venus / blob scanouts).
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

    pub fn wake_fd_raw(&self) -> RawFd {
        self.cb_state.wake_fd.as_raw_fd()
    }
}

impl Drop for VirglRenderer {
    fn drop(&mut self) {
        let cookie_ptr: *mut c_void = (&mut *self.cb_state as *mut CallbackState).cast::<c_void>();
        // SAFETY: Cleans up virglrenderer before `self.cb_state` is dropped.
        unsafe {
            (self.lib.cleanup)(cookie_ptr);
        }
        *VIRGL_ACTIVE_LOCK.lock().unwrap_or_else(|e| e.into_inner()) = false;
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
        // Verify we can fetch capset payload for every advertised capset.
        for cap in caps {
            let data = virgl.fill_caps(cap.id, cap.max_version);
            assert_eq!(data.len(), cap.max_size as usize);
        }

        // Create a real 3D scanout texture and verify zero-copy DMA-BUF export succeeds.
        let args = VirglResourceCreateArgs {
            handle: 1,
            target: 2,                                         // PIPE_TEXTURE_2D
            format: 2,                                         // VIRGL_FORMAT_B8G8R8X8_UNORM
            bind: (1 << 1) | (1 << 3) | (1 << 18) | (1 << 20), // RT | SAMPLER | SCANOUT | SHARED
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
            .expect("export 3D scanout as DMA-BUF");
        assert_eq!((dmabuf.width, dmabuf.height), (256, 256));
        assert!(dmabuf.stride >= 256 * 4);
        assert!(dmabuf.fourcc != 0);
        virgl.resource_unref(1);
    }
}

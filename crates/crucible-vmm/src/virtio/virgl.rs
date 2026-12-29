//! Dynamic `libvirglrenderer.so.1` 3D backend for `virtio-gpu` (Virgl2 OpenGL + Vulkan Venus).
//!
//! Loaded at runtime via `dlopen` so Crucible builds with zero `-devel` packages and
//! gracefully degrades to 2D scanout when `libvirglrenderer` or a host DRM render node
//! is unavailable.
//!
//! All `virgl_renderer_*` C calls execute exclusively on a single dedicated OS thread
//! (`crucible-virgl-3d`) via closure dispatch so EGL context thread-affinity is strictly
//! preserved across epoll workers, vCPU threads, and teardown.

#![allow(
    unsafe_code,
    reason = "Audited dynamic FFI bindings to libvirglrenderer.so.1 and DMA_BUF_IOCTL_SYNC"
)]

use std::collections::HashMap;
use std::ffi::{CStr, CString, c_char, c_int, c_uint, c_void};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::path::PathBuf;
use std::sync::mpsc;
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
pub const VIRGL_RENDERER_FENCE_FLAG_MERGEABLE: u32 = 1 << 0;

/// Linear DRM modifier (`DRM_FORMAT_MOD_LINEAR`).
pub const DRM_FORMAT_MOD_LINEAR: u64 = 0;
/// Invalid/unspecified DRM modifier (`DRM_FORMAT_MOD_INVALID`).
pub const DRM_FORMAT_MOD_INVALID: u64 = 0x00ff_ffff_ffff_ffff;

// Linux `DMA_BUF_IOCTL_SYNC` (`_IOW('b', 0, struct dma_buf_sync)`).
const DMA_BUF_IOCTL_SYNC: libc::Ioctl = 0x4008_6200;
const DMA_BUF_SYNC_READ: u64 = 1 << 0;
const DMA_BUF_SYNC_START: u64 = 0;
const DMA_BUF_SYNC_END: u64 = 1 << 2;

#[repr(C)]
struct DmaBufSync {
    flags: u64,
}

/// A retired GPU fence reported by `virglrenderer`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RetiredFence {
    pub ctx_id: u32,
    pub ring_idx: u32,
    pub fence_id: u64,
    /// `true` when retired from a per-context fence ring (`write_context_fence`),
    /// `false` when retired from the legacy global 32-bit fence timeline (`write_fence`).
    pub per_context: bool,
}

/// Advertised 3D capset metadata returned by `virgl_renderer_get_cap_set`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CapsetInfo {
    pub id: u32,
    pub max_version: u32,
    pub max_size: u32,
}

/// One exported DMA-BUF plane with an independently owned file descriptor.
#[derive(Debug)]
pub struct DmaBufPlane {
    pub fd: OwnedFd,
    pub offset: u32,
    pub stride: u32,
}

/// Exported zero-copy multi-plane DMA-BUF descriptor for a 3D or blob scanout resource.
#[derive(Debug)]
pub struct ExportedDmaBuf {
    pub width: u32,
    pub height: u32,
    pub fourcc: u32,
    pub modifier: u64,
    pub y0_top: bool,
    pub planes: Vec<DmaBufPlane>,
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

struct VirglLib {
    _handle: *mut c_void,
    init: unsafe extern "C" fn(*mut c_void, c_int, *mut VirglRendererCallbacks) -> c_int,
    cleanup: unsafe extern "C" fn(*mut c_void),
    reset: unsafe extern "C" fn(),
    poll: unsafe extern "C" fn(),
    get_poll_fd: unsafe extern "C" fn() -> c_int,
    get_cap_set: unsafe extern "C" fn(u32, *mut u32, *mut u32),
    fill_caps: unsafe extern "C" fn(u32, u32, *mut c_void),
    resource_create:
        unsafe extern "C" fn(*mut VirglResourceCreateArgs, *mut libc::iovec, u32) -> c_int,
    resource_unref: unsafe extern "C" fn(u32),
    resource_attach_iov: unsafe extern "C" fn(c_int, *mut libc::iovec, c_int) -> c_int,
    resource_detach_iov: unsafe extern "C" fn(c_int, *mut *mut libc::iovec, *mut c_int),
    transfer_write_iov: unsafe extern "C" fn(
        u32,
        u32,
        c_int,
        u32,
        u32,
        *mut VirglBox,
        u64,
        *mut libc::iovec,
        c_uint,
    ) -> c_int,
    transfer_read_iov: unsafe extern "C" fn(
        u32,
        u32,
        u32,
        u32,
        u32,
        *mut VirglBox,
        u64,
        *mut libc::iovec,
        c_int,
    ) -> c_int,
    submit_cmd: unsafe extern "C" fn(*mut c_void, c_int, c_int) -> c_int,
    context_create: unsafe extern "C" fn(u32, u32, *const c_char) -> c_int,
    context_create_with_flags: Option<unsafe extern "C" fn(u32, u32, u32, *const c_char) -> c_int>,
    context_destroy: unsafe extern "C" fn(u32),
    ctx_attach_resource: unsafe extern "C" fn(c_int, c_int),
    ctx_detach_resource: unsafe extern "C" fn(c_int, c_int),
    create_fence: unsafe extern "C" fn(c_int, u32) -> c_int,
    context_create_fence: Option<unsafe extern "C" fn(u32, u32, u32, u64) -> c_int>,
    context_poll: Option<unsafe extern "C" fn(u32)>,
    context_get_poll_fd: Option<unsafe extern "C" fn(u32) -> c_int>,
    get_cursor_data: unsafe extern "C" fn(u32, *mut u32, *mut u32) -> *mut c_void,
    resource_get_info_ext:
        Option<unsafe extern "C" fn(c_int, *mut VirglRendererResourceInfoExt) -> c_int>,
    get_fd_for_texture2:
        Option<unsafe extern "C" fn(u32, *mut c_int, *mut c_int, *mut c_int) -> c_int>,
    execute: Option<unsafe extern "C" fn(*mut c_void, u32) -> c_int>,
    resource_create_blob: Option<unsafe extern "C" fn(*const VirglResourceCreateBlobArgs) -> c_int>,
    resource_map: Option<unsafe extern "C" fn(u32, *mut *mut c_void, *mut u64) -> c_int>,
    resource_unmap: Option<unsafe extern "C" fn(u32) -> c_int>,
    resource_get_map_info: Option<unsafe extern "C" fn(u32, *mut u32) -> c_int>,
    resource_export_blob: Option<unsafe extern "C" fn(u32, *mut u32, *mut c_int) -> c_int>,
}

// SAFETY: `VirglLib` holds only immutable function pointers from a process-lifetime `dlopen`.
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
            let mut nix: Vec<PathBuf> = entries
                .flatten()
                .filter_map(|e| {
                    let s = e.file_name().to_string_lossy().into_owned();
                    if s.contains("virglrenderer-") && !s.ends_with(".drv") {
                        let lib = e.path().join("lib/libvirglrenderer.so.1");
                        return lib.exists().then_some(lib);
                    }
                    None
                })
                .collect();
            nix.sort();
            nix.reverse();
            for p in nix {
                if let Ok(c) = CString::new(p.to_string_lossy().as_bytes()) {
                    candidates.push(c);
                }
            }
        }

        let handle = candidates.iter().find_map(|c| {
            // SAFETY: `c` is a valid NUL-terminated library path/soname.
            let h = unsafe { libc::dlopen(c.as_ptr(), libc::RTLD_NOW | libc::RTLD_LOCAL) };
            (!h.is_null()).then_some(h)
        })?;

        macro_rules! sym {
            ($name:literal) => {{
                let cname = CStr::from_bytes_with_nul(concat!($name, "\0").as_bytes()).ok()?;
                // SAFETY: `handle` is valid and `cname` is a static NUL-terminated symbol name.
                let ptr = unsafe { libc::dlsym(handle, cname.as_ptr()) };
                if ptr.is_null() {
                    return None;
                }
                #[allow(
                    clippy::missing_transmute_annotations,
                    reason = "target fn pointer type is fixed by VirglLib field signature"
                )]
                // SAFETY: `virglrenderer.h` ABI matches the target function pointer field.
                unsafe {
                    std::mem::transmute(ptr)
                }
            }};
        }
        macro_rules! opt_sym {
            ($name:literal) => {{
                CStr::from_bytes_with_nul(concat!($name, "\0").as_bytes())
                    .ok()
                    .and_then(|cname| {
                        // SAFETY: `handle` is valid and `cname` is a static NUL-terminated name.
                        let ptr = unsafe { libc::dlsym(handle, cname.as_ptr()) };
                        #[allow(
                            clippy::missing_transmute_annotations,
                            reason = "target fn pointer type is fixed by VirglLib field signature"
                        )]
                        // SAFETY: `virglrenderer.h` ABI matches the target function pointer field.
                        (!ptr.is_null()).then(|| unsafe { std::mem::transmute(ptr) })
                    })
            }};
        }

        Some(Self {
            _handle: handle,
            init: sym!("virgl_renderer_init"),
            cleanup: sym!("virgl_renderer_cleanup"),
            reset: sym!("virgl_renderer_reset"),
            poll: sym!("virgl_renderer_poll"),
            get_poll_fd: sym!("virgl_renderer_get_poll_fd"),
            get_cap_set: sym!("virgl_renderer_get_cap_set"),
            fill_caps: sym!("virgl_renderer_fill_caps"),
            resource_create: sym!("virgl_renderer_resource_create"),
            resource_unref: sym!("virgl_renderer_resource_unref"),
            resource_attach_iov: sym!("virgl_renderer_resource_attach_iov"),
            resource_detach_iov: sym!("virgl_renderer_resource_detach_iov"),
            transfer_write_iov: sym!("virgl_renderer_transfer_write_iov"),
            transfer_read_iov: sym!("virgl_renderer_transfer_read_iov"),
            submit_cmd: sym!("virgl_renderer_submit_cmd"),
            context_create: sym!("virgl_renderer_context_create"),
            context_create_with_flags: opt_sym!("virgl_renderer_context_create_with_flags"),
            context_destroy: sym!("virgl_renderer_context_destroy"),
            ctx_attach_resource: sym!("virgl_renderer_ctx_attach_resource"),
            ctx_detach_resource: sym!("virgl_renderer_ctx_detach_resource"),
            create_fence: sym!("virgl_renderer_create_fence"),
            context_create_fence: opt_sym!("virgl_renderer_context_create_fence"),
            context_poll: opt_sym!("virgl_renderer_context_poll"),
            context_get_poll_fd: opt_sym!("virgl_renderer_context_get_poll_fd"),
            get_cursor_data: sym!("virgl_renderer_get_cursor_data"),
            resource_get_info_ext: opt_sym!("virgl_renderer_resource_get_info_ext"),
            get_fd_for_texture2: opt_sym!("virgl_renderer_get_fd_for_texture2"),
            execute: opt_sym!("virgl_renderer_execute"),
            resource_create_blob: opt_sym!("virgl_renderer_resource_create_blob"),
            resource_map: opt_sym!("virgl_renderer_resource_map"),
            resource_unmap: opt_sym!("virgl_renderer_resource_unmap"),
            resource_get_map_info: opt_sym!("virgl_renderer_resource_get_map_info"),
            resource_export_blob: opt_sym!("virgl_renderer_resource_export_blob"),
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
    // SAFETY: `cookie` points to heap-pinned `CallbackState` owned by `VirglInner`.
    let state = unsafe { &*(cookie.cast::<CallbackState>()) };
    state
        .retired_fences
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .push(RetiredFence {
            ctx_id: 0,
            ring_idx: 0,
            fence_id: u64::from(fence),
            per_context: false,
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
    // SAFETY: `cookie` points to heap-pinned `CallbackState` owned by `VirglInner`.
    let state = unsafe { &*(cookie.cast::<CallbackState>()) };
    state
        .retired_fences
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .push(RetiredFence {
            ctx_id,
            ring_idx,
            fence_id,
            per_context: true,
        });
    let _ = state.wake_fd.write(1);
}

unsafe extern "C" fn cb_get_drm_fd(_cookie: *mut c_void) -> c_int {
    let mut candidates = Vec::new();
    if let Ok(env_node) = std::env::var("CRUCIBLE_DRM_RENDER_NODE") {
        candidates.push(env_node);
    }
    if let Ok(entries) = std::fs::read_dir("/dev/dri") {
        let mut nodes: Vec<(u32, String)> = entries
            .flatten()
            .filter_map(|e| {
                let num: u32 = e
                    .file_name()
                    .into_string()
                    .ok()?
                    .strip_prefix("renderD")?
                    .parse()
                    .ok()?;
                Some((num, e.path().to_string_lossy().into_owned()))
            })
            .collect();
        nodes.sort_by_key(|(num, _)| *num);
        candidates.extend(nodes.into_iter().map(|(_, p)| p));
    }
    if candidates.is_empty() {
        candidates.extend([
            "/dev/dri/renderD128".to_owned(),
            "/dev/dri/renderD129".to_owned(),
        ]);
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
/// Nix-packaged `virgl_render_server` on a non-NixOS host) `LD_LIBRARY_PATH`.
///
/// Safe to call early at process startup before spawning worker threads.
pub fn ensure_host_graphics_env() {
    if std::path::Path::new("/.flatpak-info").exists()
        || std::path::Path::new("/run/opengl-driver/lib/gbm").exists()
    {
        return;
    }
    for (var, dirs) in [
        (
            "GBM_BACKENDS_PATH",
            [
                "/usr/lib64/gbm",
                "/lib64/gbm",
                "/usr/lib/x86_64-linux-gnu/gbm",
                "/usr/lib/gbm",
            ],
        ),
        (
            "LIBGL_DRIVERS_PATH",
            [
                "/usr/lib64/dri",
                "/lib64/dri",
                "/usr/lib/x86_64-linux-gnu/dri",
                "/usr/lib/dri",
            ],
        ),
    ] {
        if std::env::var_os(var).is_none()
            && let Some(dir) = dirs.iter().find(|d| std::path::Path::new(d).is_dir())
        {
            // SAFETY: Called early at process startup before spawning threads.
            unsafe { std::env::set_var(var, dir) };
        }
    }
    let has_system_virgl = [
        "/usr/lib64/libvirglrenderer.so.1",
        "/lib64/libvirglrenderer.so.1",
        "/usr/lib/x86_64-linux-gnu/libvirglrenderer.so.1",
        "/usr/lib/libvirglrenderer.so.1",
    ]
    .iter()
    .any(|p| std::path::Path::new(p).exists());
    if !has_system_virgl
        && let Some(dir) = ["/usr/lib64", "/usr/lib/x86_64-linux-gnu", "/usr/lib"]
            .iter()
            .find(|d| std::path::Path::new(d).is_dir())
    {
        let current = std::env::var("LD_LIBRARY_PATH").unwrap_or_default();
        if !current.split(':').any(|p| p == *dir) {
            let next = if current.is_empty() {
                (*dir).to_owned()
            } else {
                format!("{current}:{dir}")
            };
            // SAFETY: Called early at process startup before spawning threads.
            unsafe { std::env::set_var("LD_LIBRARY_PATH", next) };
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
    ) -> Option<(Self, InitResult)> {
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

        let base =
            VIRGL_RENDERER_USE_EGL | VIRGL_RENDERER_USE_SURFACELESS | VIRGL_RENDERER_THREAD_SYNC;
        let async_base = base | VIRGL_RENDERER_ASYNC_FENCE_CB;
        let mut tiers = Vec::new();
        if allow_venus {
            tiers.extend_from_slice(&[
                async_base
                    | VIRGL_RENDERER_USE_EXTERNAL_BLOB
                    | VIRGL_RENDERER_VENUS
                    | VIRGL_RENDERER_RENDER_SERVER,
                async_base | VIRGL_RENDERER_USE_EXTERNAL_BLOB | VIRGL_RENDERER_VENUS,
                base | VIRGL_RENDERER_USE_EXTERNAL_BLOB
                    | VIRGL_RENDERER_VENUS
                    | VIRGL_RENDERER_RENDER_SERVER,
                base | VIRGL_RENDERER_USE_EXTERNAL_BLOB | VIRGL_RENDERER_VENUS,
            ]);
        }
        tiers.extend_from_slice(&[
            async_base | VIRGL_RENDERER_USE_EXTERNAL_BLOB,
            base | VIRGL_RENDERER_USE_EXTERNAL_BLOB,
            base,
        ]);

        let flags = tiers.into_iter().find(|&f| {
            // SAFETY: `cookie_ptr` and `callbacks` remain heap-pinned on this thread.
            if unsafe { (lib.init)(cookie_ptr, f, &mut *callbacks) } == 0 {
                true
            } else {
                // SAFETY: Clean up failed init on the same thread before trying a lower tier.
                unsafe { (lib.cleanup)(cookie_ptr) };
                false
            }
        })?;

        let capsets: Vec<CapsetInfo> = [CAPSET_VIRGL, CAPSET_VIRGL2, CAPSET_VENUS]
            .into_iter()
            .filter_map(|id| {
                let (mut max_version, mut max_size) = (0u32, 0u32);
                // SAFETY: `virgl_renderer_init` succeeded on this thread.
                unsafe { (lib.get_cap_set)(id, &mut max_version, &mut max_size) };
                (max_size > 0).then_some(CapsetInfo {
                    id,
                    max_version,
                    max_size,
                })
            })
            .collect();

        let poll_fd = if (flags & VIRGL_RENDERER_ASYNC_FENCE_CB) != 0 {
            None
        } else {
            // SAFETY: `virglrenderer` is initialized on this thread.
            let raw = unsafe { (lib.get_poll_fd)() };
            (raw >= 0).then_some(raw)
        };
        let init = InitResult {
            supports_venus: (flags & VIRGL_RENDERER_VENUS) != 0
                && capsets.iter().any(|c| c.id == CAPSET_VENUS),
            supports_blob: lib.resource_create_blob.is_some()
                && lib.resource_map.is_some()
                && lib.resource_unmap.is_some(),
            supports_context_init: lib.context_create_with_flags.is_some()
                && lib.context_create_fence.is_some(),
            capsets: capsets.clone(),
            poll_fd,
        };
        Some((
            Self {
                lib,
                cb_state,
                _callbacks: callbacks,
                capsets,
                ctx_epoll_raw,
                ctx_poll_fds: HashMap::new(),
            },
            init,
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
            let n_planes = query.out_num_fds.min(4) as usize;
            if rc == 0 && n_planes >= 1 && query.out_fds[0] >= 0 && query.out_fourcc != 0 {
                let mut planes = Vec::with_capacity(n_planes);
                let mut seen_raw: Vec<i32> = Vec::with_capacity(n_planes);
                for i in 0..n_planes {
                    let raw = query.out_fds[i];
                    if raw < 0 {
                        break;
                    }
                    let owned = if seen_raw.contains(&raw) {
                        // Driver returned the same fd across multiple planes: duplicate so each plane owns its fd.
                        // SAFETY: `raw` is a valid open fd returned by `EXPORT_QUERY`.
                        let dup = unsafe { libc::fcntl(raw, libc::F_DUPFD_CLOEXEC, 0) };
                        if dup < 0 {
                            break;
                        }
                        // SAFETY: `dup` is a valid newly duplicated fd.
                        unsafe { OwnedFd::from_raw_fd(dup) }
                    } else {
                        seen_raw.push(raw);
                        // SAFETY: `raw` is an owned DMA-BUF fd returned by `EXPORT_QUERY`.
                        unsafe { OwnedFd::from_raw_fd(raw) }
                    };
                    let stride = if query.out_strides[i] > 0 {
                        query.out_strides[i]
                    } else if i == 0 {
                        fallback_stride
                    } else {
                        0
                    };
                    planes.push(DmaBufPlane {
                        fd: owned,
                        offset: query.out_offsets[i],
                        stride,
                    });
                }
                if !planes.is_empty() {
                    return Some(ExportedDmaBuf {
                        width: fallback_w,
                        height: fallback_h,
                        fourcc: query.out_fourcc,
                        modifier: query.out_modifier,
                        y0_top: true,
                        planes,
                    });
                }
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
                let y0_top = (info.base.flags & 1) != 0;
                if info.base.fd >= 0 {
                    // SAFETY: `fcntl(F_DUPFD_CLOEXEC)` duplicates a valid fd.
                    let dup = unsafe { libc::fcntl(info.base.fd, libc::F_DUPFD_CLOEXEC, 0) };
                    if dup >= 0 {
                        // SAFETY: `dup` is a valid newly duplicated fd.
                        let fd = unsafe { OwnedFd::from_raw_fd(dup) };
                        return Some(ExportedDmaBuf {
                            width: w,
                            height: h,
                            fourcc,
                            modifier: info.modifiers,
                            y0_top,
                            planes: vec![DmaBufPlane {
                                fd,
                                offset: fallback_offset,
                                stride: info.base.stride.max(fallback_stride),
                            }],
                        });
                    }
                }
                if info.base.tex_id != 0
                    && let Some(get_tex_fd) = self.lib.get_fd_for_texture2
                {
                    let (mut raw_fd, mut stride, mut offset) = (-1, 0, 0);
                    // SAFETY: Valid out pointers.
                    if unsafe {
                        get_tex_fd(info.base.tex_id, &mut raw_fd, &mut stride, &mut offset)
                    } == 0
                        && raw_fd >= 0
                    {
                        // SAFETY: `raw_fd` is a newly exported DMA-BUF fd owned by caller.
                        let fd = unsafe { OwnedFd::from_raw_fd(raw_fd) };
                        return Some(ExportedDmaBuf {
                            width: w,
                            height: h,
                            fourcc,
                            modifier: info.modifiers,
                            y0_top,
                            planes: vec![DmaBufPlane {
                                fd,
                                offset: offset as u32,
                                stride: (stride as u32).max(fallback_stride),
                            }],
                        });
                    }
                }
            }
        }

        if let Some(export_blob) = self.lib.resource_export_blob {
            let (mut fd_type, mut raw_fd) = (0u32, -1);
            // SAFETY: `fd_type` and `raw_fd` are valid out pointers.
            if unsafe { export_blob(res_id, &mut fd_type, &mut raw_fd) } == 0
                && fd_type == VIRGL_RENDERER_BLOB_FD_TYPE_DMABUF
                && raw_fd >= 0
            {
                // SAFETY: `raw_fd` is a newly exported DMA-BUF fd owned by caller.
                let fd = unsafe { OwnedFd::from_raw_fd(raw_fd) };
                return Some(ExportedDmaBuf {
                    width: fallback_w,
                    height: fallback_h,
                    fourcc: fallback_fourcc,
                    modifier: DRM_FORMAT_MOD_INVALID,
                    y0_top: true,
                    planes: vec![DmaBufPlane {
                        fd,
                        offset: fallback_offset,
                        stride: fallback_stride,
                    }],
                });
            }
        }
        None
    }

    fn read_scanout_rgba(
        &self,
        res_id: u32,
        width: u32,
        height: u32,
        fourcc: u32,
        crop: Option<[u32; 4]>,
    ) -> Option<(u32, u32, Vec<u8>)> {
        let [cx, cy, cw, ch] = crop.unwrap_or([0, 0, width, height]);
        let sw = cw.min(width.saturating_sub(cx));
        let sh = ch.min(height.saturating_sub(cy));
        if sw == 0 || sh == 0 || sw > 8192 || sh > 8192 {
            return None;
        }
        let row_bytes = (sw as usize).checked_mul(4)?;
        let byte_len = row_bytes.checked_mul(sh as usize)?;

        // 1. Primary path: renderer-side readback into our linear staging buffer.
        let mut raw = vec![0u8; byte_len];
        let mut iov = libc::iovec {
            iov_base: raw.as_mut_ptr().cast::<c_void>(),
            iov_len: byte_len,
        };
        let mut box_ = VirglBox {
            x: cx,
            y: cy,
            z: 0,
            w: sw,
            h: sh,
            d: 1,
        };
        // SAFETY: `raw` is exclusively owned for the duration of the synchronous FFI call.
        let rc = unsafe {
            (self.lib.transfer_read_iov)(
                res_id,
                0,
                0,
                row_bytes as u32,
                0,
                &mut box_,
                0,
                &mut iov,
                1,
            )
        };
        if rc == 0 {
            let mut rgba = vec![0u8; byte_len];
            let (src_px, _) = raw.as_chunks::<4>();
            let (dst_px, _) = rgba.as_chunks_mut::<4>();
            for (s, d) in src_px.iter().zip(dst_px.iter_mut()) {
                *d = [s[2], s[1], s[0], 0xff];
            }
            return Some((sw, sh, rgba));
        }

        // 2. Fallback for Venus / GBM blob scanouts: only CPU-mmap verified single-plane
        // linear layouts, bracketed by `DMA_BUF_IOCTL_SYNC` for host cache coherency.
        let dma = self.export_dmabuf(
            res_id,
            width,
            height,
            fourcc,
            (width as usize).checked_mul(4)? as u32,
            0,
        )?;
        if dma.planes.len() != 1 || !is_cpu_linear_modifier(dma.modifier) {
            return None;
        }
        let plane = &dma.planes[0];
        let out_w = sw.min(dma.width.saturating_sub(cx));
        let out_h = sh.min(dma.height.saturating_sub(cy));
        let src_stride = plane.stride as usize;
        let map_h = cy.checked_add(out_h)?;
        let map_len =
            (plane.offset as usize).checked_add(src_stride.checked_mul(map_h as usize)?)?;
        if out_w == 0
            || out_h == 0
            || map_len == 0
            || src_stride < (cx.checked_add(out_w)? as usize) * 4
        {
            return None;
        }

        let dmabuf_fd = plane.fd.as_raw_fd();
        let sync_start = DmaBufSync {
            flags: DMA_BUF_SYNC_START | DMA_BUF_SYNC_READ,
        };
        // SAFETY: Valid DMA-BUF fd and `DmaBufSync` struct.
        let _ = unsafe { libc::ioctl(dmabuf_fd, DMA_BUF_IOCTL_SYNC, &sync_start) };

        // SAFETY: `dmabuf_fd` is a valid exported DMA-BUF fd; `map_len` is non-zero.
        let ptr = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                map_len,
                libc::PROT_READ,
                libc::MAP_SHARED,
                dmabuf_fd,
                0,
            )
        };
        if ptr == libc::MAP_FAILED {
            let sync_end = DmaBufSync {
                flags: DMA_BUF_SYNC_END | DMA_BUF_SYNC_READ,
            };
            // SAFETY: Matching end-sync on valid DMA-BUF fd.
            let _ = unsafe { libc::ioctl(dmabuf_fd, DMA_BUF_IOCTL_SYNC, &sync_end) };
            return None;
        }

        let out_len = (out_w as usize)
            .checked_mul(out_h as usize)?
            .checked_mul(4)?;
        let mut rgba = vec![0u8; out_len];
        // SAFETY: `ptr` is mapped for `map_len` readable bytes.
        let mapped = unsafe { std::slice::from_raw_parts(ptr.cast::<u8>(), map_len) };
        convert_fourcc_rows(
            &mapped[plane.offset as usize..],
            src_stride,
            &mut rgba,
            cx as usize,
            cy as usize,
            out_w as usize,
            out_h as usize,
            dma.height as usize,
            dma.fourcc,
            dma.y0_top,
        );
        // SAFETY: `ptr` and `map_len` match the successful `mmap` above.
        unsafe {
            let _ = libc::munmap(ptr, map_len);
        }
        let sync_end = DmaBufSync {
            flags: DMA_BUF_SYNC_END | DMA_BUF_SYNC_READ,
        };
        // SAFETY: Matching end-sync on valid DMA-BUF fd.
        let _ = unsafe { libc::ioctl(dmabuf_fd, DMA_BUF_IOCTL_SYNC, &sync_end) };
        Some((out_w, out_h, rgba))
    }
}

impl Drop for VirglInner {
    fn drop(&mut self) {
        self.unregister_all_ctx_poll_fds();
        let cookie_ptr: *mut c_void = (&mut *self.cb_state as *mut CallbackState).cast::<c_void>();
        // SAFETY: Runs on the exact `crucible-virgl-3d` thread that initialized `virglrenderer`.
        unsafe { (self.lib.cleanup)(cookie_ptr) };
        *VIRGL_ACTIVE_LOCK.lock().unwrap_or_else(|e| e.into_inner()) = false;
    }
}

/// Returns `true` only when a DMA-BUF modifier represents a CPU-readable linear layout
/// (or an unspecified legacy modifier where the driver exports linear buffers).
pub fn is_cpu_linear_modifier(modifier: u64) -> bool {
    modifier == DRM_FORMAT_MOD_LINEAR || modifier == DRM_FORMAT_MOD_INVALID
}

#[allow(
    clippy::too_many_arguments,
    reason = "cropped fourcc row conversion parameters"
)]
fn convert_fourcc_rows(
    src: &[u8],
    src_stride: usize,
    dst: &mut [u8],
    crop_x: usize,
    crop_y: usize,
    width: usize,
    height: usize,
    total_height: usize,
    fourcc: u32,
    y0_top: bool,
) {
    const AB24: u32 = u32::from_le_bytes(*b"AB24");
    const XB24: u32 = u32::from_le_bytes(*b"XB24");

    let row_bytes = width * 4;
    let x_bytes = crop_x * 4;
    for y in 0..height {
        let logical_y = crop_y + y;
        let src_y = if y0_top {
            logical_y
        } else {
            total_height.saturating_sub(1 + logical_y)
        };
        let s_off = src_y * src_stride + x_bytes;
        let d_off = y * row_bytes;
        if s_off + row_bytes > src.len() || d_off + row_bytes > dst.len() {
            continue;
        }
        let (s_px, _) = src[s_off..s_off + row_bytes].as_chunks::<4>();
        let (d_px, _) = dst[d_off..d_off + row_bytes].as_chunks_mut::<4>();
        match fourcc {
            AB24 | XB24 => {
                for (s, d) in s_px.iter().zip(d_px.iter_mut()) {
                    *d = [s[0], s[1], s[2], 0xff];
                }
            }
            _ => {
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

type VirglJob = Box<dyn FnOnce(&mut VirglInner) + Send>;

enum VirglMsg {
    Job(VirglJob),
    Shutdown,
}

/// Safe, `Send` Rust handle to a live `libvirglrenderer` instance (Virgl2 + Vulkan Venus)
/// confined to its own dedicated EGL thread (`crucible-virgl-3d`) with a zero-idle-CPU
/// per-context fence poll watcher (`crucible-virgl-poll`).
pub struct VirglRenderer {
    tx: mpsc::Sender<VirglMsg>,
    thread: Option<JoinHandle<()>>,
    poll_thread: Option<JoinHandle<()>>,
    poll_stop: Arc<EventFd>,
    _ctx_epoll: OwnedFd,
    capsets: Vec<CapsetInfo>,
    poll_fd: Option<RawFd>,
    supports_blob: bool,
    supports_context_init: bool,
    supports_venus: bool,
}

impl VirglRenderer {
    pub fn try_init(wake_fd: Arc<EventFd>) -> Option<Self> {
        Self::try_init_with_options(wake_fd, true)
    }

    /// Initializes `libvirglrenderer` on `crucible-virgl-3d` with multi-tier probing.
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

        let (tx, rx) = mpsc::channel::<VirglMsg>();
        let (init_tx, init_rx) = mpsc::sync_channel::<Option<InitResult>>(1);
        let ep_raw = ctx_epoll.as_raw_fd();

        let handle = thread::Builder::new()
            .name("crucible-virgl-3d".into())
            .spawn(move || {
                let Some((mut inner, res)) = VirglInner::init(lib, wake_fd, ep_raw, allow_venus)
                else {
                    *VIRGL_ACTIVE_LOCK.lock().unwrap_or_else(|e| e.into_inner()) = false;
                    let _ = init_tx.send(None);
                    return;
                };
                let _ = init_tx.send(Some(res));
                while let Ok(msg) = rx.recv() {
                    match msg {
                        VirglMsg::Job(job) => job(&mut inner),
                        VirglMsg::Shutdown => break,
                    }
                }
                drop(inner);
            })
            .ok()?;

        let Ok(Some(init)) = init_rx.recv() else {
            let _ = handle.join();
            return None;
        };

        let poll_tx = tx.clone();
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
                        if std::io::Error::last_os_error().raw_os_error() == Some(libc::EINTR) {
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
                        let (rtx, rrx) = mpsc::sync_channel(1);
                        let job: VirglJob = Box::new(move |inner| {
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
                            let _ = rtx.send(());
                        });
                        if poll_tx.send(VirglMsg::Job(job)).is_err() || rrx.recv().is_err() {
                            return;
                        }
                    }
                }
            })
            .ok();

        Some(Self {
            tx,
            thread: Some(handle),
            poll_thread,
            poll_stop,
            _ctx_epoll: ctx_epoll,
            capsets: init.capsets,
            poll_fd: init.poll_fd,
            supports_blob: init.supports_blob,
            supports_context_init: init.supports_context_init,
            supports_venus: init.supports_venus,
        })
    }

    fn exec<R: Send + 'static>(
        &self,
        f: impl FnOnce(&mut VirglInner) -> R + Send + 'static,
    ) -> Option<R> {
        let (rtx, rrx) = mpsc::sync_channel(1);
        let job: VirglJob = Box::new(move |inner| {
            let _ = rtx.send(f(inner));
        });
        self.tx.send(VirglMsg::Job(job)).ok()?;
        rrx.recv().ok()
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
    pub fn poll_fd(&self) -> Option<RawFd> {
        self.poll_fd
    }

    pub fn poll_fences(&self) -> Vec<RetiredFence> {
        self.exec(|inner| {
            // SAFETY: Running on `crucible-virgl-3d`.
            unsafe { (inner.lib.poll)() };
            if let Some(ctx_poll) = inner.lib.context_poll {
                for &ctx_id in inner.ctx_poll_fds.keys() {
                    // SAFETY: `ctx_id` is an active context on this thread.
                    unsafe { ctx_poll(ctx_id) };
                }
            }
            std::mem::take(
                &mut *inner
                    .cb_state
                    .retired_fences
                    .lock()
                    .unwrap_or_else(|e| e.into_inner()),
            )
        })
        .unwrap_or_default()
    }

    pub fn reset(&self) {
        let _ = self.exec(|inner| {
            inner.unregister_all_ctx_poll_fds();
            // SAFETY: Running on `crucible-virgl-3d`.
            unsafe { (inner.lib.reset)() };
            inner
                .cb_state
                .retired_fences
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clear();
        });
    }

    pub fn fill_caps(&self, capset_id: u32, version: u32) -> Vec<u8> {
        self.exec(move |inner| {
            let max_size = inner
                .capsets
                .iter()
                .find(|c| c.id == capset_id)
                .map_or(0, |c| c.max_size as usize);
            let mut out = vec![0u8; max_size];
            if max_size > 0 {
                // SAFETY: `out` has `max_size` bytes as reported by `virgl_renderer_get_cap_set`.
                unsafe {
                    (inner.lib.fill_caps)(capset_id, version, out.as_mut_ptr().cast::<c_void>());
                }
            }
            out
        })
        .unwrap_or_default()
    }

    pub fn resource_create_3d(&self, mut args: VirglResourceCreateArgs) -> Result<(), i32> {
        self.exec(move |inner| {
            // SAFETY: `args` is a valid C struct.
            rc_to_result(unsafe { (inner.lib.resource_create)(&mut args, std::ptr::null_mut(), 0) })
        })
        .unwrap_or(Err(-libc::EIO))
    }

    pub fn resource_unref(&self, res_id: u32) {
        let _ = self.exec(move |inner| {
            // SAFETY: Running on `crucible-virgl-3d`.
            unsafe { (inner.lib.resource_unref)(res_id) };
        });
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
        let addr = iovecs as usize;
        self.exec(move |inner| {
            // SAFETY: Caller guarantees `addr` points to pinned iovecs until detach/unref.
            rc_to_result(unsafe {
                (inner.lib.resource_attach_iov)(
                    res_id as c_int,
                    addr as *mut libc::iovec,
                    num_iovs as c_int,
                )
            })
        })
        .unwrap_or(Err(-libc::EIO))
    }

    pub fn resource_detach_iov(&self, res_id: u32) {
        let _ = self.exec(move |inner| {
            // SAFETY: Null output pointers are permitted by `virglrenderer`.
            unsafe {
                (inner.lib.resource_detach_iov)(
                    res_id as c_int,
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                );
            }
        });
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
        self.exec(move |inner| {
            // SAFETY: Uses attached backing iovs.
            rc_to_result(unsafe {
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
            })
        })
        .unwrap_or(Err(-libc::EIO))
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
        self.exec(move |inner| {
            // SAFETY: Uses attached backing iovs.
            rc_to_result(unsafe {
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
            })
        })
        .unwrap_or(Err(-libc::EIO))
    }

    pub fn submit_cmd(&self, ctx_id: u32, cmd: &[u8]) -> Result<(), i32> {
        if cmd.len() < 4 || !cmd.len().is_multiple_of(4) {
            return Err(-libc::EINVAL);
        }
        let mut aligned = vec![0u64; cmd.len().div_ceil(8)];
        // SAFETY: `aligned` has `>= cmd.len()` writable bytes.
        unsafe {
            std::ptr::copy_nonoverlapping(
                cmd.as_ptr(),
                aligned.as_mut_ptr().cast::<u8>(),
                cmd.len(),
            );
        }
        let ndw = (cmd.len() / 4) as c_int;
        self.exec(move |inner| {
            // SAFETY: `aligned` is 8-byte aligned and holds `ndw` dwords.
            rc_to_result(unsafe {
                (inner.lib.submit_cmd)(aligned.as_mut_ptr().cast::<c_void>(), ctx_id as c_int, ndw)
            })
        })
        .unwrap_or(Err(-libc::EIO))
    }

    pub fn context_create(&self, ctx_id: u32, ctx_init: u32, name: &[u8]) -> Result<(), i32> {
        let name = name.to_vec();
        self.exec(move |inner| {
            let ptr = name.as_ptr().cast::<c_char>();
            let nlen = name.len() as u32;
            let rc = if let Some(f) = inner.lib.context_create_with_flags {
                // SAFETY: `ptr` is valid for `nlen` bytes.
                unsafe { f(ctx_id, ctx_init, nlen, ptr) }
            } else {
                // SAFETY: `ptr` is valid for `nlen` bytes.
                unsafe { (inner.lib.context_create)(ctx_id, nlen, ptr) }
            };
            if rc == 0 {
                inner.register_ctx_poll_fd(ctx_id);
            }
            rc_to_result(rc)
        })
        .unwrap_or(Err(-libc::EIO))
    }

    pub fn context_destroy(&self, ctx_id: u32) {
        let _ = self.exec(move |inner| {
            inner.unregister_ctx_poll_fd(ctx_id);
            // SAFETY: Running on `crucible-virgl-3d`.
            unsafe { (inner.lib.context_destroy)(ctx_id) };
        });
    }

    pub fn ctx_attach_resource(&self, ctx_id: u32, res_id: u32) {
        let _ = self.exec(move |inner| {
            // SAFETY: Running on `crucible-virgl-3d`.
            unsafe { (inner.lib.ctx_attach_resource)(ctx_id as c_int, res_id as c_int) };
        });
    }

    pub fn ctx_detach_resource(&self, ctx_id: u32, res_id: u32) {
        let _ = self.exec(move |inner| {
            // SAFETY: Running on `crucible-virgl-3d`.
            unsafe { (inner.lib.ctx_detach_resource)(ctx_id as c_int, res_id as c_int) };
        });
    }

    pub fn create_fence(
        &self,
        backend_fence_id: u64,
        ctx_id: u32,
        ring_idx: Option<u32>,
    ) -> Result<(), i32> {
        self.exec(move |inner| {
            let rc = if let (Some(ring), Some(f)) = (ring_idx, inner.lib.context_create_fence) {
                // SAFETY: Running on `crucible-virgl-3d`.
                unsafe {
                    f(
                        ctx_id,
                        VIRGL_RENDERER_FENCE_FLAG_MERGEABLE,
                        ring,
                        backend_fence_id,
                    )
                }
            } else {
                // Legacy 32-bit global fence timeline.
                let fence32 = (backend_fence_id as u32) as c_int;
                // SAFETY: Running on `crucible-virgl-3d`.
                unsafe { (inner.lib.create_fence)(fence32, ctx_id) }
            };
            rc_to_result(rc)
        })
        .unwrap_or(Err(-libc::EIO))
    }

    /// Creates a VirtIO-GPU `RESOURCE_BLOB` (host-visible Vulkan/Virgl or guest-backed blob).
    ///
    /// # Safety
    /// If `args.iovecs` is non-null, caller must keep the iovec slice and backing guest memory
    /// alive until resource unref.
    pub unsafe fn resource_create_blob(
        &self,
        args: &VirglResourceCreateBlobArgs,
    ) -> Result<(), i32> {
        let (res_handle, ctx_id, blob_mem, blob_flags, blob_id, size, iov_addr, num_iovs) = (
            args.res_handle,
            args.ctx_id,
            args.blob_mem,
            args.blob_flags,
            args.blob_id,
            args.size,
            args.iovecs as usize,
            args.num_iovs,
        );
        self.exec(move |inner| {
            let f = inner.lib.resource_create_blob.ok_or(-libc::ENOSYS)?;
            let c_args = VirglResourceCreateBlobArgs {
                res_handle,
                ctx_id,
                blob_mem,
                blob_flags,
                blob_id,
                size,
                iovecs: iov_addr as *const libc::iovec,
                num_iovs,
            };
            // SAFETY: Caller upholds `iovecs` lifetime when non-null.
            rc_to_result(unsafe { f(&c_args) })
        })
        .unwrap_or(Err(-libc::EIO))
    }

    pub fn resource_map(&self, res_id: u32) -> Result<(*mut c_void, u64, u32), i32> {
        self.exec(move |inner| {
            let f_map = inner.lib.resource_map.ok_or(-libc::ENOSYS)?;
            let (mut ptr, mut size) = (std::ptr::null_mut(), 0u64);
            // SAFETY: `ptr` and `size` are valid out pointers.
            rc_to_result(unsafe { f_map(res_id, &mut ptr, &mut size) })?;
            let mut map_info = 1u32;
            if let Some(f_info) = inner.lib.resource_get_map_info {
                // SAFETY: `map_info` is a valid out pointer.
                let _ = unsafe { f_info(res_id, &mut map_info) };
            }
            Ok((ptr as usize, size, map_info))
        })
        .unwrap_or(Err(-libc::EIO))
        .map(|(addr, size, info)| (addr as *mut c_void, size, info))
    }

    pub fn resource_unmap(&self, res_id: u32) -> Result<(), i32> {
        self.exec(move |inner| {
            let f = inner.lib.resource_unmap.ok_or(-libc::ENOSYS)?;
            // SAFETY: Running on `crucible-virgl-3d`.
            rc_to_result(unsafe { f(res_id) })
        })
        .unwrap_or(Err(-libc::EIO))
    }

    pub fn get_cursor_rgba(&self, res_id: u32) -> Option<(u32, u32, Vec<u8>)> {
        self.exec(move |inner| {
            let (mut w, mut h) = (0u32, 0u32);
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
                let (s_px, _) = bgra.as_chunks::<4>();
                let (d_px, _) = rgba.as_chunks_mut::<4>();
                for (s, d) in s_px.iter().zip(d_px.iter_mut()) {
                    *d = [s[2], s[1], s[0], s[3]];
                }
                Some((w, h, rgba))
            } else {
                None
            };
            if !ptr.is_null() {
                // SAFETY: `ptr` was allocated by `virgl_renderer_get_cursor_data` via `malloc`.
                unsafe { libc::free(ptr) };
            }
            out
        })
        .flatten()
    }

    pub fn export_dmabuf(
        &self,
        res_id: u32,
        fallback_w: u32,
        fallback_h: u32,
        fallback_fourcc: u32,
        fallback_stride: u32,
        fallback_offset: u32,
    ) -> Option<ExportedDmaBuf> {
        self.exec(move |inner| {
            inner.export_dmabuf(
                res_id,
                fallback_w,
                fallback_h,
                fallback_fourcc,
                fallback_stride,
                fallback_offset,
            )
        })
        .flatten()
    }

    pub fn readback_handle(&self) -> VirglReadbackHandle {
        VirglReadbackHandle {
            tx: self.tx.clone(),
        }
    }
}

/// Cloneable handle allowing `cua::FrameSurface` to read back the active 3D scanout
/// on demand on `crucible-virgl-3d` without touching EGL from caller threads.
#[derive(Clone)]
pub struct VirglReadbackHandle {
    tx: mpsc::Sender<VirglMsg>,
}

impl VirglReadbackHandle {
    pub fn read_scanout_rgba(
        &self,
        res_id: u32,
        width: u32,
        height: u32,
        fourcc: u32,
        crop: Option<[u32; 4]>,
    ) -> Option<(u32, u32, Vec<u8>)> {
        let (rtx, rrx) = mpsc::sync_channel(1);
        let job: VirglJob = Box::new(move |inner| {
            let _ = rtx.send(inner.read_scanout_rgba(res_id, width, height, fourcc, crop));
        });
        self.tx.send(VirglMsg::Job(job)).ok()?;
        rrx.recv().ok().flatten()
    }
}

impl Drop for VirglRenderer {
    fn drop(&mut self) {
        let _ = self.poll_stop.write(1);
        if let Some(h) = self.poll_thread.take() {
            let _ = h.join();
        }
        let _ = self.tx.send(VirglMsg::Shutdown);
        if let Some(h) = self.thread.take() {
            let _ = h.join();
        }
    }
}

fn rc_to_result(rc: c_int) -> Result<(), i32> {
    if rc == 0 { Ok(()) } else { Err(rc) }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cpu_linear_modifier_rejects_tiled_and_compressed() {
        assert!(is_cpu_linear_modifier(DRM_FORMAT_MOD_LINEAR));
        assert!(is_cpu_linear_modifier(DRM_FORMAT_MOD_INVALID));
        assert!(!is_cpu_linear_modifier(0x0100_0000_0000_0001)); // Intel X-tiled
        assert!(!is_cpu_linear_modifier(0x0200_0000_0000_0001)); // AMD DCC/tiled
    }

    #[test]
    fn virgl_renderer_probe_and_basic_lifecycle() {
        let wake = Arc::new(EventFd::new(libc::EFD_NONBLOCK).unwrap());
        let Some(virgl) = VirglRenderer::try_init(wake) else {
            eprintln!("SKIPPED virgl_renderer_probe_and_basic_lifecycle: no libvirglrenderer/DRM");
            return;
        };
        assert!(!virgl.capsets().is_empty());
        for cap in virgl.capsets() {
            assert_eq!(
                virgl.fill_caps(cap.id, cap.max_version).len(),
                cap.max_size as usize
            );
        }
        let args = VirglResourceCreateArgs {
            handle: 1,
            target: 2, // PIPE_TEXTURE_2D
            format: 1, // B8G8R8A8_UNORM
            bind: (1 << 1) | (1 << 3) | (1 << 19),
            width: 64,
            height: 64,
            depth: 1,
            array_size: 1,
            ..Default::default()
        };
        assert!(virgl.resource_create_3d(args).is_ok());
        virgl.resource_unref(1);
    }
}

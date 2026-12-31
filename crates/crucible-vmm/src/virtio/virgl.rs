//! Dynamic `libvirglrenderer.so.1` 3D backend for `virtio-gpu` (Virgl2 OpenGL + Vulkan Venus).
//!
//! Loaded at runtime via `libloading` so Crucible builds with zero `-devel` packages and
//! gracefully degrades to 2D scanout when `libvirglrenderer` or a host DRM render node
//! is unavailable. All `virgl_renderer_*` C calls execute exclusively on `crucible-virgl-3d`.

#![allow(
    unsafe_code,
    reason = "Audited dynamic FFI bindings to libvirglrenderer.so.1 and DMA_BUF_IOCTL_SYNC"
)]

use std::collections::HashMap;
use std::ffi::{c_char, c_int, c_uint, c_void};
use std::fs::OpenOptions;
use std::os::fd::{AsRawFd, BorrowedFd, FromRawFd, IntoRawFd, OwnedFd, RawFd};
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::sync::{Arc, OnceLock};
use std::thread::{self, JoinHandle};

use libloading::Library;
use parking_lot::Mutex;
use rustix::io::fcntl_dupfd_cloexec;
use vmm_sys_util::epoll::{ControlOperation, Epoll, EpollEvent, EventSet};
use vmm_sys_util::eventfd::EventFd;
use zerocopy::{FromBytes, Immutable, IntoBytes, KnownLayout};

pub const CAPSET_VIRGL: u32 = 1;
pub const CAPSET_VIRGL2: u32 = 2;
pub const CAPSET_VENUS: u32 = 4;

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

pub const DRM_FORMAT_MOD_LINEAR: u64 = 0;
pub const DRM_FORMAT_MOD_INVALID: u64 = 0x00ff_ffff_ffff_ffff;

const DMA_BUF_IOCTL_SYNC: libc::Ioctl = 0x4008_6200;
const DMA_BUF_SYNC_READ: u64 = 1 << 0;
const DMA_BUF_SYNC_START: u64 = 0;
const DMA_BUF_SYNC_END: u64 = 1 << 2;

#[repr(C)]
struct DmaBufSync {
    flags: u64,
}

struct DmaBufSyncGuard(RawFd);
impl DmaBufSyncGuard {
    fn start_read(fd: RawFd) -> Self {
        let sync = DmaBufSync {
            flags: DMA_BUF_SYNC_START | DMA_BUF_SYNC_READ,
        };
        // SAFETY: Valid DMA-BUF fd and `DmaBufSync` struct.
        let _ = unsafe { libc::ioctl(fd, DMA_BUF_IOCTL_SYNC, &sync) };
        Self(fd)
    }
}
impl Drop for DmaBufSyncGuard {
    fn drop(&mut self) {
        let sync = DmaBufSync {
            flags: DMA_BUF_SYNC_END | DMA_BUF_SYNC_READ,
        };
        // SAFETY: Matching end-sync on valid DMA-BUF fd.
        let _ = unsafe { libc::ioctl(self.0, DMA_BUF_IOCTL_SYNC, &sync) };
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RetiredFence {
    pub ctx_id: u32,
    pub ring_idx: u32,
    pub fence_id: u64,
    pub per_context: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CapsetInfo {
    pub id: u32,
    pub max_version: u32,
    pub max_size: u32,
}

#[derive(Debug)]
pub struct DmaBufPlane {
    pub fd: OwnedFd,
    pub offset: u32,
    pub stride: u32,
}

#[derive(Debug)]
pub struct ExportedDmaBuf {
    pub width: u32,
    pub height: u32,
    pub fourcc: u32,
    pub modifier: u64,
    pub y0_top: bool,
    pub planes: Vec<DmaBufPlane>,
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default, FromBytes, IntoBytes, Immutable, KnownLayout)]
pub struct VirglBox {
    pub x: u32,
    pub y: u32,
    pub z: u32,
    pub w: u32,
    pub h: u32,
    pub d: u32,
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default, FromBytes, IntoBytes, Immutable, KnownLayout)]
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

#[derive(Debug, Clone, Copy)]
pub struct Transfer3dArgs {
    pub res_id: u32,
    pub ctx_id: u32,
    pub level: u32,
    pub stride: u32,
    pub layer_stride: u32,
    pub box_: VirglBox,
    pub offset: u64,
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

macro_rules! define_virgl_lib {
    (
        required { $($req_field:ident : $req_sym:literal => $req_ty:ty,)* }
        optional { $($opt_field:ident : $opt_sym:literal => $opt_ty:ty,)* }
    ) => {
        struct VirglLib {
            _lib: Library,
            $($req_field: $req_ty,)*
            $($opt_field: Option<$opt_ty>,)*
        }

        impl VirglLib {
            fn load_symbols(lib: Library) -> Option<Self> {
                // SAFETY: `virglrenderer.h` ABI matches each signature; `_lib` stays pinned for `'static`.
                $(let $req_field: $req_ty = *unsafe { lib.get(concat!($req_sym, "\0").as_bytes()) }.ok()?;)*
                // SAFETY: `virglrenderer.h` ABI matches each optional signature; `_lib` stays pinned for `'static`.
                $(let $opt_field: Option<$opt_ty> = unsafe { lib.get(concat!($opt_sym, "\0").as_bytes()) }.ok().map(|s| *s);)*
                Some(Self { _lib: lib, $($req_field,)* $($opt_field,)* })
            }
        }
    };
}

define_virgl_lib! {
    required {
        init: "virgl_renderer_init" => unsafe extern "C" fn(*mut c_void, c_int, *mut VirglRendererCallbacks) -> c_int,
        cleanup: "virgl_renderer_cleanup" => unsafe extern "C" fn(*mut c_void),
        reset: "virgl_renderer_reset" => unsafe extern "C" fn(),
        poll: "virgl_renderer_poll" => unsafe extern "C" fn(),
        get_poll_fd: "virgl_renderer_get_poll_fd" => unsafe extern "C" fn() -> c_int,
        get_cap_set: "virgl_renderer_get_cap_set" => unsafe extern "C" fn(u32, *mut u32, *mut u32),
        fill_caps: "virgl_renderer_fill_caps" => unsafe extern "C" fn(u32, u32, *mut c_void),
        resource_create: "virgl_renderer_resource_create" => unsafe extern "C" fn(*mut VirglResourceCreateArgs, *mut libc::iovec, u32) -> c_int,
        resource_unref: "virgl_renderer_resource_unref" => unsafe extern "C" fn(u32),
        resource_attach_iov: "virgl_renderer_resource_attach_iov" => unsafe extern "C" fn(c_int, *mut libc::iovec, c_int) -> c_int,
        resource_detach_iov: "virgl_renderer_resource_detach_iov" => unsafe extern "C" fn(c_int, *mut *mut libc::iovec, *mut c_int),
        transfer_write_iov: "virgl_renderer_transfer_write_iov" => unsafe extern "C" fn(u32, u32, c_int, u32, u32, *mut VirglBox, u64, *mut libc::iovec, c_uint) -> c_int,
        transfer_read_iov: "virgl_renderer_transfer_read_iov" => unsafe extern "C" fn(u32, u32, u32, u32, u32, *mut VirglBox, u64, *mut libc::iovec, c_int) -> c_int,
        submit_cmd: "virgl_renderer_submit_cmd" => unsafe extern "C" fn(*mut c_void, c_int, c_int) -> c_int,
        force_ctx_0: "virgl_renderer_force_ctx_0" => unsafe extern "C" fn(),
        context_create: "virgl_renderer_context_create" => unsafe extern "C" fn(u32, u32, *const c_char) -> c_int,
        context_destroy: "virgl_renderer_context_destroy" => unsafe extern "C" fn(u32),
        ctx_attach_resource: "virgl_renderer_ctx_attach_resource" => unsafe extern "C" fn(c_int, c_int),
        ctx_detach_resource: "virgl_renderer_ctx_detach_resource" => unsafe extern "C" fn(c_int, c_int),
        create_fence: "virgl_renderer_create_fence" => unsafe extern "C" fn(c_int, u32) -> c_int,
        get_cursor_data: "virgl_renderer_get_cursor_data" => unsafe extern "C" fn(u32, *mut u32, *mut u32) -> *mut c_void,
    }
    optional {
        context_create_with_flags: "virgl_renderer_context_create_with_flags" => unsafe extern "C" fn(u32, u32, u32, *const c_char) -> c_int,
        context_create_fence: "virgl_renderer_context_create_fence" => unsafe extern "C" fn(u32, u32, u32, u64) -> c_int,
        context_poll: "virgl_renderer_context_poll" => unsafe extern "C" fn(u32),
        context_get_poll_fd: "virgl_renderer_context_get_poll_fd" => unsafe extern "C" fn(u32) -> c_int,
        resource_get_info_ext: "virgl_renderer_resource_get_info_ext" => unsafe extern "C" fn(c_int, *mut VirglRendererResourceInfoExt) -> c_int,
        get_fd_for_texture2: "virgl_renderer_get_fd_for_texture2" => unsafe extern "C" fn(u32, *mut c_int, *mut c_int, *mut c_int) -> c_int,
        execute: "virgl_renderer_execute" => unsafe extern "C" fn(*mut c_void, u32) -> c_int,
        resource_create_blob: "virgl_renderer_resource_create_blob" => unsafe extern "C" fn(*const VirglResourceCreateBlobArgs) -> c_int,
        resource_map: "virgl_renderer_resource_map" => unsafe extern "C" fn(u32, *mut *mut c_void, *mut u64) -> c_int,
        resource_unmap: "virgl_renderer_resource_unmap" => unsafe extern "C" fn(u32) -> c_int,
        resource_get_map_info: "virgl_renderer_resource_get_map_info" => unsafe extern "C" fn(u32, *mut u32) -> c_int,
        resource_export_blob: "virgl_renderer_resource_export_blob" => unsafe extern "C" fn(u32, *mut u32, *mut c_int) -> c_int,
    }
}

impl VirglLib {
    fn load() -> Option<&'static Self> {
        static LIB: OnceLock<Option<VirglLib>> = OnceLock::new();
        LIB.get_or_init(Self::try_dlopen).as_ref()
    }

    fn try_dlopen() -> Option<Self> {
        let mut candidates: Vec<PathBuf> = std::env::var("CRUCIBLE_VIRGLRENDERER_PATH")
            .ok()
            .into_iter()
            .map(PathBuf::from)
            .collect();
        candidates.extend(
            [
                "libvirglrenderer.so.1",
                "libvirglrenderer.so",
                "/app/lib/libvirglrenderer.so.1",
                "/usr/lib64/libvirglrenderer.so.1",
                "/lib64/libvirglrenderer.so.1",
                "/usr/lib/x86_64-linux-gnu/libvirglrenderer.so.1",
                "/usr/lib/libvirglrenderer.so.1",
            ]
            .into_iter()
            .map(PathBuf::from),
        );
        if let Ok(home) = std::env::var("HOME") {
            let p = PathBuf::from(home).join(".nix-profile/lib/libvirglrenderer.so.1");
            if p.exists() {
                candidates.push(p);
            }
        }
        if let Ok(entries) = std::fs::read_dir("/nix/store") {
            let mut nix: Vec<PathBuf> = entries
                .flatten()
                .filter_map(|e| {
                    let s = e.file_name().to_string_lossy().into_owned();
                    (s.contains("virglrenderer-") && !s.ends_with(".drv")).then(|| {
                        let lib = e.path().join("lib/libvirglrenderer.so.1");
                        lib.exists().then_some(lib)
                    })?
                })
                .collect();
            nix.sort();
            nix.reverse();
            candidates.extend(nix);
        }
        // SAFETY: Loading the trusted system/Flatpak `libvirglrenderer.so.1` shared object.
        let lib = candidates
            .iter()
            .find_map(|p| unsafe { Library::new(p) }.ok())?;
        Self::load_symbols(lib)
    }
}

struct CallbackState {
    retired_fences: Mutex<Vec<RetiredFence>>,
    wake_fd: Arc<EventFd>,
}

impl CallbackState {
    fn push_fence(cookie: *mut c_void, fence: RetiredFence) {
        if cookie.is_null() {
            return;
        }
        // SAFETY: `cookie` points to heap-pinned `CallbackState` owned by `VirglInner`.
        let state = unsafe { &*(cookie.cast::<Self>()) };
        state.retired_fences.lock().push(fence);
        let _ = state.wake_fd.write(1);
    }
}

unsafe extern "C" fn cb_write_fence(cookie: *mut c_void, fence: u32) {
    CallbackState::push_fence(
        cookie,
        RetiredFence {
            ctx_id: 0,
            ring_idx: 0,
            fence_id: u64::from(fence),
            per_context: false,
        },
    );
}

unsafe extern "C" fn cb_write_context_fence(
    cookie: *mut c_void,
    ctx_id: u32,
    ring_idx: u32,
    fence_id: u64,
) {
    CallbackState::push_fence(
        cookie,
        RetiredFence {
            ctx_id,
            ring_idx,
            fence_id,
            per_context: true,
        },
    );
}

unsafe extern "C" fn cb_get_drm_fd(_cookie: *mut c_void) -> c_int {
    let mut candidates: Vec<String> = std::env::var("CRUCIBLE_DRM_RENDER_NODE")
        .ok()
        .into_iter()
        .collect();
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
    candidates
        .into_iter()
        .find_map(|p| OpenOptions::new().read(true).write(true).open(p).ok())
        .map_or(-1, IntoRawFd::into_raw_fd)
}

static VIRGL_ACTIVE_LOCK: Mutex<bool> = Mutex::new(false);

/// Configures host `GBM_BACKENDS_PATH`, `LIBGL_DRIVERS_PATH`, and `LD_LIBRARY_PATH`
/// early at process startup before spawning worker threads.
pub fn ensure_host_graphics_env() {
    if Path::new("/.flatpak-info").exists() || Path::new("/run/opengl-driver/lib/gbm").exists() {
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
            && let Some(dir) = dirs.iter().find(|d| Path::new(d).is_dir())
        {
            // SAFETY: Called early at process startup before spawning threads.
            unsafe { std::env::set_var(var, dir) };
        }
    }
    let has_sys = [
        "/usr/lib64/libvirglrenderer.so.1",
        "/lib64/libvirglrenderer.so.1",
        "/usr/lib/x86_64-linux-gnu/libvirglrenderer.so.1",
        "/usr/lib/libvirglrenderer.so.1",
    ]
    .iter()
    .any(|p| Path::new(p).exists());
    if !has_sys
        && let Some(dir) = ["/usr/lib64", "/usr/lib/x86_64-linux-gnu", "/usr/lib"]
            .iter()
            .find(|d| Path::new(d).is_dir())
    {
        let cur = std::env::var("LD_LIBRARY_PATH").unwrap_or_default();
        if !cur.split(':').any(|p| p == *dir) {
            let next = if cur.is_empty() {
                (*dir).to_owned()
            } else {
                format!("{cur}:{dir}")
            };
            // SAFETY: Called early at process startup before spawning threads.
            unsafe { std::env::set_var("LD_LIBRARY_PATH", next) };
        }
    }
}

struct VirglInner {
    lib: &'static VirglLib,
    cb_state: Box<CallbackState>,
    _callbacks: Box<VirglRendererCallbacks>,
    capsets: Vec<CapsetInfo>,
    ctx_epoll: Arc<Epoll>,
    ctx_poll_fds: HashMap<u32, RawFd>,
}

impl VirglInner {
    fn init(
        lib: &'static VirglLib,
        wake_fd: Arc<EventFd>,
        ctx_epoll: Arc<Epoll>,
        allow_venus: bool,
    ) -> Option<(Self, InitResult)> {
        let mut cb_state = Box::new(CallbackState {
            retired_fences: Mutex::new(Vec::new()),
            wake_fd,
        });
        let cookie_ptr = (&mut *cb_state as *mut CallbackState).cast::<c_void>();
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

        let poll_fd = ((flags & VIRGL_RENDERER_ASYNC_FENCE_CB) == 0)
            .then(|| {
                // SAFETY: `virglrenderer` is initialized on this thread.
                unsafe { (lib.get_poll_fd)() }
            })
            .filter(|&fd| fd >= 0);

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
                ctx_epoll,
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
        if fd >= 0
            && self
                .ctx_epoll
                .ctl(
                    ControlOperation::Add,
                    fd,
                    EpollEvent::new(EventSet::IN, u64::from(ctx_id)),
                )
                .is_ok()
        {
            self.ctx_poll_fds.insert(ctx_id, fd);
        }
    }

    fn unregister_ctx_poll_fd(&mut self, ctx_id: u32) {
        if let Some(fd) = self.ctx_poll_fds.remove(&ctx_id) {
            let _ = self
                .ctx_epoll
                .ctl(ControlOperation::Delete, fd, EpollEvent::default());
        }
    }

    fn unregister_all_ctx_poll_fds(&mut self) {
        for (_, fd) in self.ctx_poll_fds.drain() {
            let _ = self
                .ctx_epoll
                .ctl(ControlOperation::Delete, fd, EpollEvent::default());
        }
    }

    fn export_dmabuf(
        &self,
        res_id: u32,
        fb_w: u32,
        fb_h: u32,
        fb_fourcc: u32,
        fb_stride: u32,
        fb_offset: u32,
    ) -> Option<ExportedDmaBuf> {
        if let Some(exec) = self.lib.execute {
            let mut q = VirglRendererExportQuery {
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
            // SAFETY: `q` is a properly sized `VirglRendererExportQuery`.
            let rc = unsafe { exec((&mut q as *mut VirglRendererExportQuery).cast(), q.hdr.size) };
            let n = q.out_num_fds.min(4) as usize;
            if rc == 0 && n >= 1 && q.out_fds[0] >= 0 && q.out_fourcc != 0 {
                let mut planes = Vec::with_capacity(n);
                let mut seen = Vec::with_capacity(n);
                for i in 0..n {
                    let raw = q.out_fds[i];
                    if raw < 0 {
                        break;
                    }
                    let fd = if seen.contains(&raw) {
                        // SAFETY: `raw` is a valid open fd returned by `EXPORT_QUERY`.
                        let Ok(dup) =
                            fcntl_dupfd_cloexec(unsafe { BorrowedFd::borrow_raw(raw) }, 0)
                        else {
                            break;
                        };
                        dup
                    } else {
                        seen.push(raw);
                        // SAFETY: `raw` is an owned DMA-BUF fd returned by `EXPORT_QUERY`.
                        unsafe { OwnedFd::from_raw_fd(raw) }
                    };
                    let stride = nonzero_or(q.out_strides[i], if i == 0 { fb_stride } else { 0 });
                    planes.push(DmaBufPlane {
                        fd,
                        offset: q.out_offsets[i],
                        stride,
                    });
                }
                if !planes.is_empty() {
                    return Some(ExportedDmaBuf {
                        width: fb_w,
                        height: fb_h,
                        fourcc: q.out_fourcc,
                        modifier: q.out_modifier,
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
                let w = nonzero_or(info.base.width, fb_w);
                let h = nonzero_or(info.base.height, fb_h);
                let fourcc = nonzero_or(info.base.drm_fourcc as u32, fb_fourcc);
                let y0_top = (info.base.flags & 1) != 0;
                if info.base.fd >= 0
                    // SAFETY: `info.base.fd` is a valid fd returned by `resource_get_info_ext`.
                    && let Ok(fd) = fcntl_dupfd_cloexec(unsafe { BorrowedFd::borrow_raw(info.base.fd) }, 0)
                {
                    return Some(ExportedDmaBuf {
                        width: w,
                        height: h,
                        fourcc,
                        modifier: info.modifiers,
                        y0_top,
                        planes: vec![DmaBufPlane {
                            fd,
                            offset: fb_offset,
                            stride: info.base.stride.max(fb_stride),
                        }],
                    });
                }
                if info.base.tex_id != 0
                    && let Some(get_tex) = self.lib.get_fd_for_texture2
                {
                    let (mut raw_fd, mut stride, mut offset) = (-1, 0, 0);
                    // SAFETY: Valid out pointers.
                    if unsafe { get_tex(info.base.tex_id, &mut raw_fd, &mut stride, &mut offset) }
                        == 0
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
                                stride: (stride as u32).max(fb_stride),
                            }],
                        });
                    }
                }
            }
        }

        if let Some(export_blob) = self.lib.resource_export_blob {
            let (mut fd_type, mut raw_fd) = (0u32, -1);
            // SAFETY: Valid out pointers.
            if unsafe { export_blob(res_id, &mut fd_type, &mut raw_fd) } == 0
                && fd_type == VIRGL_RENDERER_BLOB_FD_TYPE_DMABUF
                && raw_fd >= 0
            {
                // SAFETY: `raw_fd` is a newly exported DMA-BUF fd owned by caller.
                let fd = unsafe { OwnedFd::from_raw_fd(raw_fd) };
                return Some(ExportedDmaBuf {
                    width: fb_w,
                    height: fb_h,
                    fourcc: fb_fourcc,
                    modifier: DRM_FORMAT_MOD_INVALID,
                    y0_top: true,
                    planes: vec![DmaBufPlane {
                        fd,
                        offset: fb_offset,
                        stride: fb_stride,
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
        let (sw, sh) = (
            cw.min(width.saturating_sub(cx)),
            ch.min(height.saturating_sub(cy)),
        );
        if sw == 0 || sh == 0 || sw > 8192 || sh > 8192 {
            return None;
        }
        let row_bytes = (sw as usize).checked_mul(4)?;
        let byte_len = row_bytes.checked_mul(sh as usize)?;

        // 1. Primary path: renderer-side readback into our linear staging buffer.
        let mut raw = vec![0u8; byte_len];
        let mut iov = libc::iovec {
            iov_base: raw.as_mut_ptr().cast(),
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
            swizzle_bgra_to_rgba(&raw, &mut rgba, false);
            return Some((sw, sh, rgba));
        }

        // 2. Fallback for Venus / GBM blob scanouts: CPU-mmap only verified linear layouts.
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
        let (out_w, out_h) = (
            sw.min(dma.width.saturating_sub(cx)),
            sh.min(dma.height.saturating_sub(cy)),
        );
        let src_stride = plane.stride as usize;
        let map_len = (plane.offset as usize)
            .checked_add(src_stride.checked_mul(cy.checked_add(out_h)? as usize)?)?;
        if out_w == 0
            || out_h == 0
            || map_len == 0
            || src_stride < (cx.checked_add(out_w)? as usize) * 4
        {
            return None;
        }

        let dmabuf_fd = plane.fd.as_raw_fd();
        let _sync_guard = DmaBufSyncGuard::start_read(dmabuf_fd);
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
            return None;
        }

        let mut rgba = vec![
            0u8;
            (out_w as usize)
                .checked_mul(out_h as usize)?
                .checked_mul(4)?
        ];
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
        Some((out_w, out_h, rgba))
    }
}

impl Drop for VirglInner {
    fn drop(&mut self) {
        self.unregister_all_ctx_poll_fds();
        let cookie_ptr = (&mut *self.cb_state as *mut CallbackState).cast::<c_void>();
        // SAFETY: Runs on the exact `crucible-virgl-3d` thread that initialized `virglrenderer`.
        unsafe { (self.lib.cleanup)(cookie_ptr) };
        *VIRGL_ACTIVE_LOCK.lock() = false;
    }
}

pub fn is_cpu_linear_modifier(modifier: u64) -> bool {
    modifier == DRM_FORMAT_MOD_LINEAR || modifier == DRM_FORMAT_MOD_INVALID
}

fn nonzero_or(val: u32, fallback: u32) -> u32 {
    if val != 0 { val } else { fallback }
}

fn swizzle_bgra_to_rgba(src: &[u8], dst: &mut [u8], preserve_alpha: bool) {
    let ((s_px, _), (d_px, _)) = (src.as_chunks::<4>(), dst.as_chunks_mut::<4>());
    for (s, d) in s_px.iter().zip(d_px.iter_mut()) {
        *d = [s[2], s[1], s[0], if preserve_alpha { s[3] } else { 0xff }];
    }
}

#[allow(clippy::too_many_arguments, reason = "cropped fourcc row conversion")]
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
    let (row_bytes, x_bytes) = (width * 4, crop_x * 4);
    for y in 0..height {
        let logical_y = crop_y + y;
        let src_y = if y0_top {
            logical_y
        } else {
            total_height.saturating_sub(1 + logical_y)
        };
        let (s_off, d_off) = (src_y * src_stride + x_bytes, y * row_bytes);
        if s_off + row_bytes > src.len() || d_off + row_bytes > dst.len() {
            continue;
        }
        let s_row = &src[s_off..s_off + row_bytes];
        let d_row = &mut dst[d_off..d_off + row_bytes];
        if matches!(fourcc, AB24 | XB24) {
            let ((s_px, _), (d_px, _)) = (s_row.as_chunks::<4>(), d_row.as_chunks_mut::<4>());
            for (s, d) in s_px.iter().zip(d_px.iter_mut()) {
                *d = [s[0], s[1], s[2], 0xff];
            }
        } else {
            swizzle_bgra_to_rgba(s_row, d_row, false);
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

fn dispatch_job<R: Send + 'static>(
    tx: &mpsc::Sender<VirglMsg>,
    f: impl FnOnce(&mut VirglInner) -> R + Send + 'static,
) -> Option<R> {
    let (rtx, rrx) = mpsc::sync_channel(1);
    tx.send(VirglMsg::Job(Box::new(move |inner| {
        let _ = rtx.send(f(inner));
    })))
    .ok()?;
    rrx.recv().ok()
}

/// Safe, `Send` Rust handle to a live `libvirglrenderer` instance (Virgl2 + Vulkan Venus).
pub struct VirglRenderer {
    tx: mpsc::Sender<VirglMsg>,
    thread: Option<JoinHandle<()>>,
    poll_thread: Option<JoinHandle<()>>,
    poll_stop: Arc<EventFd>,
    _ctx_epoll: Arc<Epoll>,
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

    pub fn try_init_with_options(wake_fd: Arc<EventFd>, allow_venus: bool) -> Option<Self> {
        let lib = VirglLib::load()?;
        let ctx_epoll = Arc::new(Epoll::new().ok()?);
        let poll_stop = Arc::new(EventFd::new(libc::EFD_NONBLOCK).ok()?);
        ctx_epoll
            .ctl(
                ControlOperation::Add,
                poll_stop.as_raw_fd(),
                EpollEvent::new(EventSet::IN, EPOLL_TOKEN_STOP),
            )
            .ok()?;

        {
            let mut active = VIRGL_ACTIVE_LOCK.lock();
            if *active {
                return None;
            }
            *active = true;
        }

        let (tx, rx) = mpsc::channel::<VirglMsg>();
        let (init_tx, init_rx) = mpsc::sync_channel::<Option<InitResult>>(1);
        let ep_for_inner = Arc::clone(&ctx_epoll);

        let handle = thread::Builder::new()
            .name("crucible-virgl-3d".into())
            .spawn(move || {
                let Some((mut inner, res)) =
                    VirglInner::init(lib, wake_fd, ep_for_inner, allow_venus)
                else {
                    *VIRGL_ACTIVE_LOCK.lock() = false;
                    let _ = init_tx.send(None);
                    return;
                };
                let _ = init_tx.send(Some(res));
                while let Ok(VirglMsg::Job(job)) = rx.recv() {
                    job(&mut inner);
                }
                drop(inner);
            })
            .ok()?;

        let Ok(Some(init)) = init_rx.recv() else {
            let _ = handle.join();
            return None;
        };

        let poll_tx = tx.clone();
        let ep_for_poll = Arc::clone(&ctx_epoll);
        let poll_thread = thread::Builder::new()
            .name("crucible-virgl-poll".into())
            .spawn(move || {
                let mut events = [EpollEvent::default(); 16];
                loop {
                    let n = match ep_for_poll.wait(-1, &mut events) {
                        Ok(n) => n,
                        Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                        Err(_) => break,
                    };
                    for ev in &events[..n] {
                        if ev.data() == EPOLL_TOKEN_STOP {
                            return;
                        }
                        let ctx_id = ev.data() as u32;
                        let hangup = ev
                            .event_set()
                            .intersects(EventSet::HANG_UP | EventSet::ERROR);
                        if dispatch_job(&poll_tx, move |inner| {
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
                        })
                        .is_none()
                        {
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
        dispatch_job(&self.tx, f)
    }

    fn exec_rc(
        &self,
        f: impl FnOnce(&mut VirglInner) -> c_int + Send + 'static,
    ) -> Result<(), i32> {
        self.exec(|inner| rc_to_result(f(inner)))
            .unwrap_or(Err(-libc::EIO))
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
            std::mem::take(&mut *inner.cb_state.retired_fences.lock())
        })
        .unwrap_or_default()
    }

    pub fn reset(&self) {
        let _ = self.exec(|inner| {
            inner.unregister_all_ctx_poll_fds();
            // SAFETY: Running on `crucible-virgl-3d`.
            unsafe { (inner.lib.reset)() };
            inner.cb_state.retired_fences.lock().clear();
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
                unsafe { (inner.lib.fill_caps)(capset_id, version, out.as_mut_ptr().cast()) };
            }
            out
        })
        .unwrap_or_default()
    }

    pub fn resource_create_3d(&self, mut args: VirglResourceCreateArgs) -> Result<(), i32> {
        // SAFETY: `args` is a valid C struct.
        self.exec_rc(move |inner| unsafe {
            (inner.lib.resource_create)(&mut args, std::ptr::null_mut(), 0)
        })
    }

    pub fn resource_unref(&self, res_id: u32) {
        // SAFETY: Running on `crucible-virgl-3d`.
        let _ = self.exec(move |inner| unsafe { (inner.lib.resource_unref)(res_id) });
    }

    /// # Safety
    /// Caller must keep `iovecs` and underlying guest memory valid until detach or unref.
    pub unsafe fn resource_attach_iov(
        &self,
        res_id: u32,
        iovecs: *mut libc::iovec,
        num_iovs: usize,
    ) -> Result<(), i32> {
        let addr = iovecs as usize;
        // SAFETY: Caller guarantees `addr` points to pinned iovecs until detach/unref.
        self.exec_rc(move |inner| unsafe {
            (inner.lib.resource_attach_iov)(
                res_id as c_int,
                addr as *mut libc::iovec,
                num_iovs as c_int,
            )
        })
    }

    pub fn resource_detach_iov(&self, res_id: u32) {
        // SAFETY: Null output pointers are permitted by `virglrenderer`.
        let _ = self.exec(move |inner| unsafe {
            (inner.lib.resource_detach_iov)(
                res_id as c_int,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
            );
        });
    }

    pub fn transfer_3d(&self, to_host: bool, mut req: Transfer3dArgs) -> Result<(), i32> {
        self.exec_rc(move |inner| {
            if to_host {
                // SAFETY: Uses attached backing iovs.
                unsafe {
                    (inner.lib.transfer_write_iov)(
                        req.res_id,
                        req.ctx_id,
                        req.level as c_int,
                        req.stride,
                        req.layer_stride,
                        &mut req.box_,
                        req.offset,
                        std::ptr::null_mut(),
                        0,
                    )
                }
            } else {
                // SAFETY: Uses attached backing iovs.
                unsafe {
                    (inner.lib.transfer_read_iov)(
                        req.res_id,
                        req.ctx_id,
                        req.level,
                        req.stride,
                        req.layer_stride,
                        &mut req.box_,
                        req.offset,
                        std::ptr::null_mut(),
                        0,
                    )
                }
            }
        })
    }

    pub fn submit_cmd(&self, ctx_id: u32, cmd: &[u8]) -> Result<(), i32> {
        if cmd.len() < 4 || !cmd.len().is_multiple_of(4) {
            return Err(-libc::EINVAL);
        }
        let mut aligned = vec![0u64; cmd.len().div_ceil(8)];
        bytemuck::cast_slice_mut::<u64, u8>(&mut aligned)[..cmd.len()].copy_from_slice(cmd);
        let ndw = (cmd.len() / 4) as c_int;
        // SAFETY: `aligned` is 8-byte aligned and holds `ndw` dwords.
        self.exec_rc(move |inner| unsafe {
            (inner.lib.submit_cmd)(aligned.as_mut_ptr().cast(), ctx_id as c_int, ndw)
        })
    }

    pub fn context_create(&self, ctx_id: u32, ctx_init: u32, name: &[u8]) -> Result<(), i32> {
        let name = name.to_vec();
        self.exec_rc(move |inner| {
            let (ptr, nlen) = (name.as_ptr().cast::<c_char>(), name.len() as u32);
            let rc = if let Some(f) = inner.lib.context_create_with_flags {
                // SAFETY: `ptr` is valid for `nlen` bytes.
                unsafe { f(ctx_id, ctx_init, nlen, ptr) }
            } else {
                // SAFETY: `ptr` is valid for `nlen` bytes.
                unsafe { (inner.lib.context_create)(ctx_id, nlen, ptr) }
            };
            // Creating a vrend context makes its EGL context current without
            // updating vrend's cached current_ctx. Rebind context zero so the
            // next submit switches back even if it targets the previous guest
            // context. Otherwise context-local VAOs can be used in the wrong GL
            // context. Do this here, not on every draw or fence.
            // SAFETY: We own the initialized renderer on its dedicated thread.
            unsafe { (inner.lib.force_ctx_0)() };
            if rc == 0 {
                inner.register_ctx_poll_fd(ctx_id);
            }
            rc
        })
    }

    pub fn context_destroy(&self, ctx_id: u32) {
        let _ = self.exec(move |inner| {
            inner.unregister_ctx_poll_fd(ctx_id);
            // SAFETY: Running on `crucible-virgl-3d`.
            unsafe { (inner.lib.context_destroy)(ctx_id) };
        });
    }

    pub fn ctx_attach_resource(&self, ctx_id: u32, res_id: u32) {
        // SAFETY: Running on `crucible-virgl-3d`.
        let _ = self.exec(move |inner| unsafe {
            (inner.lib.ctx_attach_resource)(ctx_id as c_int, res_id as c_int)
        });
    }

    pub fn ctx_detach_resource(&self, ctx_id: u32, res_id: u32) {
        // SAFETY: Running on `crucible-virgl-3d`.
        let _ = self.exec(move |inner| unsafe {
            (inner.lib.ctx_detach_resource)(ctx_id as c_int, res_id as c_int)
        });
    }

    pub fn create_fence(
        &self,
        backend_fence_id: u64,
        ctx_id: u32,
        ring_idx: Option<u32>,
    ) -> Result<(), i32> {
        self.exec_rc(move |inner| {
            if let (Some(ring), Some(f)) = (ring_idx, inner.lib.context_create_fence) {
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
                // SAFETY: Running on `crucible-virgl-3d`.
                unsafe { (inner.lib.create_fence)((backend_fence_id as u32) as c_int, ctx_id) }
            }
        })
    }

    /// # Safety
    /// If `args.iovecs` is non-null, caller must keep it and backing guest memory alive until unref.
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
        self.exec_rc(move |inner| {
            let Some(f) = inner.lib.resource_create_blob else {
                return -libc::ENOSYS;
            };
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
            unsafe { f(&c_args) }
        })
    }

    pub fn resource_map(&self, res_id: u32) -> Result<(*mut c_void, u64, u32), i32> {
        self.exec(move |inner| {
            let f_map = inner.lib.resource_map.ok_or(-libc::ENOSYS)?;
            let (mut ptr, mut size) = (std::ptr::null_mut(), 0u64);
            // SAFETY: Valid out pointers.
            rc_to_result(unsafe { f_map(res_id, &mut ptr, &mut size) })?;
            let mut map_info = 1u32;
            if let Some(f_info) = inner.lib.resource_get_map_info {
                // SAFETY: Valid out pointer.
                let _ = unsafe { f_info(res_id, &mut map_info) };
            }
            Ok((ptr as usize, size, map_info))
        })
        .unwrap_or(Err(-libc::EIO))
        .map(|(addr, size, info)| (addr as *mut c_void, size, info))
    }

    pub fn resource_unmap(&self, res_id: u32) -> Result<(), i32> {
        self.exec_rc(move |inner| {
            let Some(f) = inner.lib.resource_unmap else {
                return -libc::ENOSYS;
            };
            // SAFETY: Running on `crucible-virgl-3d`.
            unsafe { f(res_id) }
        })
    }

    pub fn get_cursor_rgba(&self, res_id: u32) -> Option<(u32, u32, Vec<u8>)> {
        self.exec(move |inner| {
            let (mut w, mut h) = (0u32, 0u32);
            // SAFETY: Valid out pointers; returned buffer is malloc-allocated.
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
                swizzle_bgra_to_rgba(bgra, &mut rgba, true);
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
        fb_w: u32,
        fb_h: u32,
        fb_fourcc: u32,
        fb_stride: u32,
        fb_offset: u32,
    ) -> Option<ExportedDmaBuf> {
        self.exec(move |inner| {
            inner.export_dmabuf(res_id, fb_w, fb_h, fb_fourcc, fb_stride, fb_offset)
        })
        .flatten()
    }

    pub fn readback_handle(&self) -> VirglReadbackHandle {
        VirglReadbackHandle {
            tx: self.tx.clone(),
        }
    }
}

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
        dispatch_job(&self.tx, move |inner| {
            inner.read_scanout_rgba(res_id, width, height, fourcc, crop)
        })
        .flatten()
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
        assert!(!is_cpu_linear_modifier(0x0100_0000_0000_0001));
        assert!(!is_cpu_linear_modifier(0x0200_0000_0000_0001));
    }

    #[test]
    fn virgl_renderer_probe_and_basic_lifecycle() {
        let wake = Arc::new(EventFd::new(libc::EFD_NONBLOCK).unwrap());
        let Some(virgl) = VirglRenderer::try_init(wake) else {
            eprintln!("SKIPPED virgl_renderer_probe_and_basic_lifecycle: no libvirglrenderer/DRM");
            return;
        };
        assert!(!virgl.capsets().is_empty());
        // A NOP selects a context without requiring guest shaders or resources.
        // VAOs are per-context, so returning to A after creating B must restore
        // the actual EGL context even if virgl's cache still thinks A is current.
        let current = || {
            virgl
                .exec(|_| {
                    // SAFETY: Query EGL on the renderer thread. libvirglrenderer keeps
                    // EGL loaded and the handle is only compared, never dereferenced.
                    unsafe {
                        let lib = Library::new("libEGL.so.1").unwrap();
                        let get = lib
                            .get::<unsafe extern "C" fn() -> *mut c_void>(b"eglGetCurrentContext\0")
                            .unwrap();
                        get() as usize
                    }
                })
                .unwrap()
        };
        virgl.context_create(1, CAPSET_VIRGL2, b"first").unwrap();
        virgl.submit_cmd(1, &[0; 4]).unwrap();
        let first = current();
        assert_ne!(first, 0);
        virgl.context_create(2, CAPSET_VIRGL2, b"second").unwrap();
        virgl.submit_cmd(1, &[0; 4]).unwrap();
        assert_eq!(current(), first);
        virgl.submit_cmd(2, &[0; 4]).unwrap();
        assert_ne!(current(), first);
        virgl.context_destroy(2);
        virgl.context_destroy(1);
        for cap in virgl.capsets() {
            assert_eq!(
                virgl.fill_caps(cap.id, cap.max_version).len(),
                cap.max_size as usize
            );
        }
        let args = VirglResourceCreateArgs {
            handle: 1,
            target: 2,
            format: 1,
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

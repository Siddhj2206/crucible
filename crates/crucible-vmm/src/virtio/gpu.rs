//! Modern VirtIO 1.2 GPU 2D + 3D device (`virtio-gpu`, device ID 16) with:
//! - `VIRTIO_GPU_F_VIRGL` + `VIRTIO_GPU_F_RESOURCE_BLOB` + `VIRTIO_GPU_F_CONTEXT_INIT`
//!   (Virgl2 OpenGL + Vulkan Venus via dynamically loaded `libvirglrenderer.so.1`)
//! - Dynamic 64-bit PCIe BAR2 `RESOURCE_BLOB` KVM memory slot mapping
//! - Asynchronous per-context fence completion (`virgl_renderer_get_poll_fd` + `EventFd`)
//! - `VIRTIO_GPU_F_EDID` dynamic guest display resize (EDID 1.4 DTD + config IRQ)
//! - Hardware cursor plane (`UPDATE_CURSOR` / `MOVE_CURSOR`, 2D & 3D)
//! - Zero-copy `DMA-BUF` (3D) and shared-`memfd` (2D) scanout delivery over `display.sock`
//! - Event-driven `DamageRect` publishing into `cua::FrameSurface`

#![allow(
    unsafe_code,
    reason = "Audited memfd_create, GuestMemoryMmap iovec translation, and dynamic KVM blob slots"
)]

use std::collections::HashMap;
use std::fs::File;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::fs::FileExt;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use vmm_sys_util::eventfd::EventFd;

use crate::cua::{DamageRect, FrameSurface};
use crate::error::Result;
use crate::kvm::{KvmSlotLease, KvmSlotManager};
use crate::memory::DmaMemory;
use crate::virtio::virgl::{
    VirglBox, VirglRenderer, VirglResourceCreateArgs, VirglResourceCreateBlobArgs,
};
use crate::virtio::{
    HostEventWake, QueueLimits, VIRTIO_DEVICE_GPU, VIRTIO_F_VERSION_1, ValidatedDesc, VirtQueue,
    VirtioDevice, write_to_descs,
};

// VirtIO GPU feature flags
const VIRTIO_GPU_F_VIRGL: u64 = 1 << 0;
const VIRTIO_GPU_F_EDID: u64 = 1 << 1;
const VIRTIO_GPU_F_RESOURCE_BLOB: u64 = 1 << 3;
const VIRTIO_GPU_F_CONTEXT_INIT: u64 = 1 << 4;

// VirtIO GPU ctrl header flags
const VIRTIO_GPU_FLAG_FENCE: u32 = 1 << 0;
const VIRTIO_GPU_FLAG_INFO_RING_IDX: u32 = 1 << 1;

// VirtIO GPU config events
const VIRTIO_GPU_EVENT_DISPLAY: u32 = 1 << 0;

// VirtIO GPU 2D, 3D, Blob & cursor commands
const CMD_GET_DISPLAY_INFO: u32 = 0x0100;
const CMD_RESOURCE_CREATE_2D: u32 = 0x0101;
const CMD_RESOURCE_UNREF: u32 = 0x0102;
const CMD_SET_SCANOUT: u32 = 0x0103;
const CMD_RESOURCE_FLUSH: u32 = 0x0104;
const CMD_TRANSFER_TO_HOST_2D: u32 = 0x0105;
const CMD_RESOURCE_ATTACH_BACKING: u32 = 0x0106;
const CMD_RESOURCE_DETACH_BACKING: u32 = 0x0107;
const CMD_GET_CAPSET_INFO: u32 = 0x0108;
const CMD_GET_CAPSET: u32 = 0x0109;
const CMD_GET_EDID: u32 = 0x010a;
const CMD_RESOURCE_CREATE_BLOB: u32 = 0x010c;
const CMD_SET_SCANOUT_BLOB: u32 = 0x010d;
const CMD_CTX_CREATE: u32 = 0x0200;
const CMD_CTX_DESTROY: u32 = 0x0201;
const CMD_CTX_ATTACH_RESOURCE: u32 = 0x0202;
const CMD_CTX_DETACH_RESOURCE: u32 = 0x0203;
const CMD_RESOURCE_CREATE_3D: u32 = 0x0204;
const CMD_TRANSFER_TO_HOST_3D: u32 = 0x0205;
const CMD_TRANSFER_FROM_HOST_3D: u32 = 0x0206;
const CMD_SUBMIT_3D: u32 = 0x0207;
const CMD_RESOURCE_MAP_BLOB: u32 = 0x0208;
const CMD_RESOURCE_UNMAP_BLOB: u32 = 0x0209;
const CMD_UPDATE_CURSOR: u32 = 0x0300;
const CMD_MOVE_CURSOR: u32 = 0x0301;

// VirtIO GPU responses
const RESP_OK_NODATA: u32 = 0x1100;
const RESP_OK_DISPLAY_INFO: u32 = 0x1101;
const RESP_OK_CAPSET_INFO: u32 = 0x1102;
const RESP_OK_CAPSET: u32 = 0x1103;
const RESP_OK_EDID: u32 = 0x1104;
const RESP_OK_MAP_INFO: u32 = 0x1106;
const RESP_ERR_UNSPEC: u32 = 0x1200;
const RESP_ERR_INVALID_RESOURCE_ID: u32 = 0x1203;
const RESP_ERR_INVALID_CONTEXT_ID: u32 = 0x1204;
const RESP_ERR_INVALID_PARAMETER: u32 = 0x1205;

// Pixel formats
const FORMAT_B8G8R8A8_UNORM: u32 = 1;
const FORMAT_B8G8R8X8_UNORM: u32 = 2;
const FORMAT_A8R8G8B8_UNORM: u32 = 3;
const FORMAT_X8R8G8B8_UNORM: u32 = 4;
const FORMAT_R8G8B8A8_UNORM: u32 = 67;
const FORMAT_R8G8B8X8_UNORM: u32 = 134;

// DRM FourCC codes for scanout fallback mapping
const DRM_FORMAT_ARGB8888: u32 = u32::from_le_bytes(*b"AR24");
const DRM_FORMAT_XRGB8888: u32 = u32::from_le_bytes(*b"XR24");
const DRM_FORMAT_ABGR8888: u32 = u32::from_le_bytes(*b"AB24");
const DRM_FORMAT_XBGR8888: u32 = u32::from_le_bytes(*b"XB24");

const CTRL_HDR_SIZE: usize = 24;
const MAX_TOTAL_GPU_RESOURCE_BYTES: usize = 512 * 1024 * 1024; // 512 MiB cumulative guest 2D budget

/// Default 64-bit PCIe Shared Memory BAR2 size for host-visible `RESOURCE_BLOB` mappings (4 GiB).
pub const GPU_SHM_BAR_SIZE: u64 = 4 * 1024 * 1024 * 1024;

/// Events emitted by [`VirtioGpu`] to Crucible's native `display.sock` server.
#[derive(Debug)]
pub enum GpuDisplayEvent {
    /// New shared-`memfd` RGBA8888 scanout buffer (sent once per 2D resolution change).
    ScanoutMemfd {
        fd: OwnedFd,
        width: u32,
        height: u32,
        stride: u32,
    },
    /// Zero-copy 3D / Venus DMA-BUF scanout (sent when scanout resource or layout changes).
    ScanoutDmaBuf {
        fd: OwnedFd,
        width: u32,
        height: u32,
        stride: u32,
        offset: u32,
        fourcc: u32,
        modifier: u64,
        y0_top: bool,
    },
    /// Dirty rectangle updated in-place inside the active scanout buffer (`memfd` or `DMA-BUF`).
    Damage(DamageRect),
    /// Guest hardware cursor bitmap updated (tightly packed RGBA8888).
    CursorDefine {
        width: u32,
        height: u32,
        hot_x: i32,
        hot_y: i32,
        rgba: Vec<u8>,
    },
    /// Guest hardware cursor position and visibility changed.
    CursorMove { x: i32, y: i32, visible: bool },
    /// Guest disabled scanout 0 (blanked or modeset teardown).
    Disabled,
}

/// Callback sink receiving live scanout/damage/cursor updates from [`VirtioGpu`].
pub type GpuEventSink = Arc<dyn Fn(GpuDisplayEvent) + Send + Sync>;

/// Configuration for optional 3D acceleration (`Virgl2` + `Venus`) on [`VirtioGpu`].
pub struct Gpu3dConfig {
    pub kvm_slots: Arc<KvmSlotManager>,
    pub shm_base_gpa: Arc<AtomicU64>,
    pub shm_size: u64,
    pub allow_venus: bool,
}

/// Shared `memfd` backing store for zero-copy 2D scanout delivery over `SCM_RIGHTS`.
struct ScanoutMemfd {
    file: File,
    len: usize,
    width: u32,
    height: u32,
}

impl ScanoutMemfd {
    fn new(width: u32, height: u32) -> Option<Self> {
        let len = (width as usize)
            .checked_mul(height as usize)?
            .checked_mul(4)?;
        if len == 0 {
            return None;
        }
        // SAFETY: `memfd_create` with a static C string and `MFD_CLOEXEC | MFD_ALLOW_SEALING`.
        let raw_fd = unsafe {
            libc::memfd_create(
                c"crucible-scanout".as_ptr(),
                libc::MFD_CLOEXEC | libc::MFD_ALLOW_SEALING,
            )
        };
        if raw_fd < 0 {
            return None;
        }
        // SAFETY: `raw_fd` is a valid newly created memfd.
        let fd = unsafe { OwnedFd::from_raw_fd(raw_fd) };
        // SAFETY: `fd` is a valid memfd; `len` fits in `off_t`.
        if unsafe { libc::ftruncate(fd.as_raw_fd(), len as libc::off_t) } != 0 {
            return None;
        }
        let seals = libc::F_SEAL_SHRINK | libc::F_SEAL_GROW | libc::F_SEAL_SEAL;
        // SAFETY: `fd` is a valid memfd created with `MFD_ALLOW_SEALING`.
        if unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_ADD_SEALS, seals) } != 0 {
            return None;
        }
        Some(Self {
            file: File::from(fd),
            len,
            width,
            height,
        })
    }

    fn write_at(&self, offset: usize, data: &[u8]) {
        if offset
            .checked_add(data.len())
            .is_some_and(|e| e <= self.len)
        {
            let _ = self.file.write_all_at(data, offset as u64);
        }
    }

    fn duplicate_fd(&self) -> Option<OwnedFd> {
        self.file.try_clone().ok().map(OwnedFd::from)
    }
}

#[derive(Debug, Clone, Copy)]
struct BackingEntry {
    addr: u64,
    length: u32,
}

struct GpuResource2D {
    width: u32,
    height: u32,
    format: u32,
    pixels: Vec<u8>, // Canonical RGBA8888
    backing: Vec<BackingEntry>,
}

struct MappedBlob {
    lease: KvmSlotLease,
}

/// Heap-pinned `libc::iovec` slice pointing into `GuestMemoryMmap` (valid for VM lifetime).
struct SendIovecs(Box<[libc::iovec]>);

// SAFETY: Every `iov_base` points into `GuestMemoryMmap` backed by the VM's `memfd`,
// which stays mapped for the lifetime of `VirtioGpu` and is accessed under `VirtioPciDevice`'s mutex.
unsafe impl Send for SendIovecs {}

struct GpuResource3D {
    width: u32,
    height: u32,
    fourcc: u32,
    stride: u32,
    offset: u32,
    /// Heap-pinned backing iovecs kept alive while attached to `virglrenderer`.
    _iovecs: Option<SendIovecs>,
    mapped_blob: Option<MappedBlob>,
}

struct PendingFence {
    head: u16,
    resp_descs: Vec<ValidatedDesc>,
    resp_bytes: Vec<u8>,
    ctx_id: u32,
    ring_idx: u32,
    fence_id: u64,
}

/// Thread-safe handle allowing the display server to request dynamic guest
/// display resizes (EDID + `VIRTIO_GPU_EVENT_DISPLAY` config IRQ) at 0% idle CPU.
#[derive(Clone)]
pub struct VirtioGpuHandle {
    pending_resize: Arc<Mutex<Option<(u32, u32)>>>,
    wake_fd: Arc<EventFd>,
}

impl VirtioGpuHandle {
    /// Requests a guest display resize to `(width, height)` pixels.
    pub fn request_resize(&self, width: u32, height: u32) {
        let w = (width.clamp(64, 7680) / 2) * 2;
        let h = height.clamp(64, 4320);
        *self
            .pending_resize
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = Some((w, h));
        let _ = self.wake_fd.write(1);
    }
}

type Active3dScanout = Arc<Mutex<Option<(u32, u32, u32, u32)>>>;

/// VirtIO 1.2 GPU 2D + 3D (Virgl2 + Vulkan Venus) device.
pub struct VirtioGpu {
    width: u32,
    height: u32,
    events_read: u32,
    // `virgl` MUST be dropped before `resources_3d` so `virgl_renderer_cleanup`
    // finishes while every `GpuResource3D._iovecs` backing slice is still alive.
    virgl: Option<VirglRenderer>,
    resources_2d: HashMap<u32, GpuResource2D>,
    resources_3d: HashMap<u32, GpuResource3D>,
    total_resource_bytes: usize,
    scanout_resource_id: u32,
    scanout_rect: Option<DamageRect>,
    scanout_dmabuf_exported_id: Option<u32>,
    active_3d_scanout: Active3dScanout,
    scanout_memfd: Option<ScanoutMemfd>,
    cursor_visible: bool,
    surface: Arc<FrameSurface>,
    event_sink: Option<GpuEventSink>,
    pending_resize: Arc<Mutex<Option<(u32, u32)>>>,
    wake_fd: Arc<EventFd>,
    gpu_3d: Option<Gpu3dConfig>,
    pending_fences: Vec<PendingFence>,
    trace_gpu: bool,
}

impl Drop for VirtioGpu {
    fn drop(&mut self) {
        if self.unmap_all_blobs().is_ok() {
            // Explicitly tear down `virglrenderer` before `resources_3d` drops its `SendIovecs`.
            self.virgl = None;
        }
    }
}

impl VirtioGpu {
    pub fn new(width: u32, height: u32, surface: Arc<FrameSurface>) -> Self {
        let (gpu, _handle) = Self::new_with_handle(width, height, surface, None);
        gpu
    }

    pub fn new_with_handle(
        width: u32,
        height: u32,
        surface: Arc<FrameSurface>,
        event_sink: Option<GpuEventSink>,
    ) -> (Self, VirtioGpuHandle) {
        Self::new_with_options(width, height, surface, event_sink, None)
    }

    /// Creates a [`VirtioGpu`] with optional 3D acceleration (`Virgl2` + `Vulkan Venus`).
    ///
    /// When `gpu_3d` is `Some(...)`, attempts to initialize `libvirglrenderer.so.1`;
    /// falls back cleanly to 2D if the library or host DRM render node is unavailable.
    pub fn new_with_options(
        width: u32,
        height: u32,
        surface: Arc<FrameSurface>,
        event_sink: Option<GpuEventSink>,
        gpu_3d: Option<Gpu3dConfig>,
    ) -> (Self, VirtioGpuHandle) {
        let pending_resize = Arc::new(Mutex::new(None));
        let wake_fd = Arc::new(
            EventFd::new(libc::EFD_NONBLOCK).expect("eventfd creation for VirtioGpu must succeed"),
        );
        let handle = VirtioGpuHandle {
            pending_resize: Arc::clone(&pending_resize),
            wake_fd: Arc::clone(&wake_fd),
        };
        let virgl = if let Some(cfg) = &gpu_3d {
            VirglRenderer::try_init_with_options(Arc::clone(&wake_fd), cfg.allow_venus)
        } else {
            None
        };
        let active_3d_scanout: Active3dScanout = Arc::new(Mutex::new(None));
        if let Some(v) = &virgl {
            let rb_handle = v.readback_handle();
            let active_ref = Arc::clone(&active_3d_scanout);
            surface.set_readback(Some(Arc::new(move || {
                let (res_id, w, h, fourcc) =
                    (*active_ref.lock().unwrap_or_else(|e| e.into_inner()))?;
                rb_handle.read_scanout_rgba(res_id, w, h, fourcc)
            })));
        }
        let gpu = Self {
            width,
            height,
            events_read: 0,
            resources_2d: HashMap::new(),
            resources_3d: HashMap::new(),
            total_resource_bytes: 0,
            scanout_resource_id: 0,
            scanout_rect: None,
            scanout_dmabuf_exported_id: None,
            active_3d_scanout,
            scanout_memfd: None,
            cursor_visible: false,
            surface,
            event_sink,
            pending_resize,
            wake_fd,
            virgl,
            gpu_3d,
            pending_fences: Vec::new(),
            trace_gpu: std::env::var_os("CRUCIBLE_TRACE_GPU").is_some(),
        };
        (gpu, handle)
    }

    /// Returns `true` if 3D acceleration (`Virgl2` / `Venus`) is active.
    pub fn has_3d(&self) -> bool {
        self.virgl.is_some()
    }

    /// Returns `true` if Vulkan Venus acceleration is active.
    pub fn has_venus(&self) -> bool {
        self.virgl
            .as_ref()
            .is_some_and(VirglRenderer::supports_venus)
    }

    pub fn set_event_sink(&mut self, sink: GpuEventSink) {
        self.event_sink = Some(sink);
    }

    fn emit(&self, ev: GpuDisplayEvent) {
        if let Some(sink) = &self.event_sink {
            sink(ev);
        }
    }

    /// Unmaps a host-visible GPU blob from KVM first, and ONLY releases the virglrenderer
    /// mapping if KVM slot removal succeeds. If KVM unmap fails, the backing mapping is
    /// retained (and `KvmSlotManager::has_failed()` is latched) so KVM never holds a dangling pointer.
    fn unmap_blob_resource(&mut self, res_id: u32) -> Result<()> {
        if let Some(res) = self.resources_3d.get_mut(&res_id)
            && let Some(mapped) = res.mapped_blob.take()
        {
            if let Some(cfg) = &self.gpu_3d
                && let Err(err) = cfg.kvm_slots.unmap_lease(mapped.lease)
            {
                eprintln!(
                    "[virtio-gpu] fatal: KVM unmap failed for resource {res_id}; retaining host mapping: {err}"
                );
                return Err(err);
            }
            if let Some(virgl) = &self.virgl {
                let _ = virgl.resource_unmap(res_id);
            }
        }
        Ok(())
    }

    fn unmap_all_blobs(&mut self) -> Result<()> {
        let ids: Vec<u32> = self.resources_3d.keys().copied().collect();
        let mut first_err = None;
        for id in ids {
            if let Err(err) = self.unmap_blob_resource(id)
                && first_err.is_none()
            {
                first_err = Some(err);
            }
        }
        match first_err {
            Some(err) => Err(err),
            None => Ok(()),
        }
    }

    fn export_and_emit_dmabuf(&mut self, res_id: u32) -> bool {
        let Some(virgl) = &self.virgl else {
            return false;
        };
        let Some(res) = self.resources_3d.get(&res_id) else {
            return false;
        };
        let fallback_w = if res.width > 0 { res.width } else { self.width };
        let fallback_h = if res.height > 0 {
            res.height
        } else {
            self.height
        };
        let fallback_fourcc = if res.fourcc != 0 {
            res.fourcc
        } else {
            DRM_FORMAT_XRGB8888
        };
        let fallback_stride = if res.stride > 0 {
            res.stride
        } else {
            fallback_w.saturating_mul(4)
        };
        let fallback_offset = res.offset;

        if let Some(dma) = virgl.export_dmabuf(
            res_id,
            fallback_w,
            fallback_h,
            fallback_fourcc,
            fallback_stride,
            fallback_offset,
        ) {
            let (out_w, out_h) = match self.scanout_rect {
                Some(sr) if sr.width > 0 && sr.height > 0 => {
                    (dma.width.min(sr.width), dma.height.min(sr.height))
                }
                _ => (dma.width, dma.height),
            };
            self.scanout_memfd = None;
            self.scanout_dmabuf_exported_id = Some(res_id);
            *self
                .active_3d_scanout
                .lock()
                .unwrap_or_else(|e| e.into_inner()) = Some((res_id, out_w, out_h, dma.fourcc));
            self.emit(GpuDisplayEvent::ScanoutDmaBuf {
                fd: dma.fd,
                width: out_w,
                height: out_h,
                stride: dma.stride,
                offset: dma.offset,
                fourcc: dma.fourcc,
                modifier: dma.modifier,
                y0_top: dma.y0_top,
            });
            return true;
        }
        false
    }

    #[allow(
        clippy::too_many_arguments,
        reason = "scanout crop + dirty-rect memfd sync parameters"
    )]
    fn sync_scanout_memfd(
        scanout_dmabuf_exported_id: &mut Option<u32>,
        scanout_memfd: &mut Option<ScanoutMemfd>,
        event_sink: Option<&GpuEventSink>,
        scanout_w: u32,
        scanout_h: u32,
        src_pixels: &[u8],
        src_stride_px: u32,
        src_origin_x: u32,
        src_origin_y: u32,
        rect: DamageRect,
    ) {
        *scanout_dmabuf_exported_id = None;
        let needs_new = scanout_memfd
            .as_ref()
            .is_none_or(|m| m.width != scanout_w || m.height != scanout_h);
        if needs_new {
            if let Some(memfd) = ScanoutMemfd::new(scanout_w, scanout_h) {
                let dst_stride = (scanout_w as usize) * 4;
                let src_stride = (src_stride_px as usize) * 4;
                if src_origin_x == 0 && src_origin_y == 0 && src_stride == dst_stride {
                    let copy_len = memfd.len.min(src_pixels.len());
                    memfd.write_at(0, &src_pixels[..copy_len]);
                } else {
                    for row in 0..(scanout_h as usize) {
                        let src_off = ((src_origin_y as usize) + row) * src_stride
                            + (src_origin_x as usize) * 4;
                        let dst_off = row * dst_stride;
                        if src_off + dst_stride <= src_pixels.len() {
                            memfd.write_at(dst_off, &src_pixels[src_off..src_off + dst_stride]);
                        }
                    }
                }
                let dup = memfd.duplicate_fd();
                *scanout_memfd = Some(memfd);
                if let Some(fd) = dup
                    && let Some(sink) = event_sink
                {
                    sink(GpuDisplayEvent::ScanoutMemfd {
                        fd,
                        width: scanout_w,
                        height: scanout_h,
                        stride: scanout_w.saturating_mul(4),
                    });
                }
            }
            return;
        }

        if let Some(memfd) = scanout_memfd.as_ref() {
            let dst_stride = (scanout_w as usize) * 4;
            let src_stride = (src_stride_px as usize) * 4;
            let copy_h = rect.height.min(scanout_h.saturating_sub(rect.y)) as usize;
            let copy_w = rect.width.min(scanout_w.saturating_sub(rect.x)) as usize;
            let row_bytes = copy_w * 4;
            for row in 0..copy_h {
                let dst_y = (rect.y as usize) + row;
                let src_off = ((src_origin_y as usize) + dst_y) * src_stride
                    + ((src_origin_x + rect.x) as usize) * 4;
                let dst_off = dst_y * dst_stride + (rect.x as usize) * 4;
                if dst_off + row_bytes <= memfd.len && src_off + row_bytes <= src_pixels.len() {
                    memfd.write_at(dst_off, &src_pixels[src_off..src_off + row_bytes]);
                }
            }
            if let Some(sink) = event_sink {
                sink(GpuDisplayEvent::Damage(rect));
            }
        }
    }

    fn translate_guest_iovecs(
        entries_slice: &[u8],
        nr_entries: usize,
        mem: &DmaMemory,
    ) -> Option<SendIovecs> {
        const MAX_IOVEC_ENTRIES: usize = 65_536;
        if nr_entries > MAX_IOVEC_ENTRIES || nr_entries > entries_slice.len() / 16 {
            return None;
        }
        let mut iovs = Vec::with_capacity(nr_entries);
        for i in 0..nr_entries {
            let off = i * 16;
            let gpa = read_u64_le(entries_slice, off);
            let len = read_u32_le(entries_slice, off + 8) as usize;
            if len == 0 {
                continue;
            }
            let slice = mem.get_host_slice(gpa, len).ok()?;
            iovs.push(libc::iovec {
                iov_base: slice.ptr_guard_mut().as_ptr().cast::<libc::c_void>(),
                iov_len: len,
            });
        }
        Some(SendIovecs(iovs.into_boxed_slice()))
    }

    fn handle_ctrl(&mut self, req: &[u8], mem: &DmaMemory) -> (Vec<u8>, bool) {
        if req.len() < CTRL_HDR_SIZE {
            return (make_hdr(RESP_ERR_INVALID_PARAMETER, 0), false);
        }
        let cmd_type = read_u32_le(req, 0);
        let flags = read_u32_le(req, 4);
        let fence_id = read_u64_le(req, 8);
        let ctx_id = read_u32_le(req, 16);
        let ring_idx = u32::from(req[20]);

        let mut is_3d_cmd = false;

        let mut resp = match cmd_type {
            CMD_GET_DISPLAY_INFO => {
                let mut out = vec![0u8; CTRL_HDR_SIZE + 16 * 24];
                out[0..4].copy_from_slice(&RESP_OK_DISPLAY_INFO.to_le_bytes());
                let s0 = CTRL_HDR_SIZE;
                out[s0 + 8..s0 + 12].copy_from_slice(&self.width.to_le_bytes());
                out[s0 + 12..s0 + 16].copy_from_slice(&self.height.to_le_bytes());
                out[s0 + 16..s0 + 20].copy_from_slice(&1u32.to_le_bytes());
                out
            }
            CMD_GET_EDID if req.len() >= CTRL_HDR_SIZE + 8 => {
                let scanout = read_u32_le(req, CTRL_HDR_SIZE);
                if scanout != 0 {
                    make_hdr(RESP_ERR_INVALID_PARAMETER, 0)
                } else {
                    let mut out = vec![0u8; CTRL_HDR_SIZE + 8 + 1024];
                    out[0..4].copy_from_slice(&RESP_OK_EDID.to_le_bytes());
                    out[CTRL_HDR_SIZE..CTRL_HDR_SIZE + 4].copy_from_slice(&128u32.to_le_bytes());
                    let edid = generate_edid_1_4(self.width, self.height);
                    out[CTRL_HDR_SIZE + 8..CTRL_HDR_SIZE + 8 + 128].copy_from_slice(&edid);
                    out
                }
            }
            CMD_GET_CAPSET_INFO if req.len() >= CTRL_HDR_SIZE + 4 => {
                let idx = read_u32_le(req, CTRL_HDR_SIZE) as usize;
                if let Some(cap) = self.virgl.as_ref().and_then(|v| v.capsets().get(idx)) {
                    let mut out = vec![0u8; CTRL_HDR_SIZE + 16];
                    out[0..4].copy_from_slice(&RESP_OK_CAPSET_INFO.to_le_bytes());
                    out[CTRL_HDR_SIZE..CTRL_HDR_SIZE + 4].copy_from_slice(&cap.id.to_le_bytes());
                    out[CTRL_HDR_SIZE + 4..CTRL_HDR_SIZE + 8]
                        .copy_from_slice(&cap.max_version.to_le_bytes());
                    out[CTRL_HDR_SIZE + 8..CTRL_HDR_SIZE + 12]
                        .copy_from_slice(&cap.max_size.to_le_bytes());
                    out
                } else {
                    make_hdr(RESP_ERR_INVALID_PARAMETER, 0)
                }
            }
            CMD_GET_CAPSET if req.len() >= CTRL_HDR_SIZE + 8 => {
                let cap_id = read_u32_le(req, CTRL_HDR_SIZE);
                let cap_ver = read_u32_le(req, CTRL_HDR_SIZE + 4);
                if let Some(virgl) = &self.virgl {
                    let data = virgl.fill_caps(cap_id, cap_ver);
                    if data.is_empty() {
                        make_hdr(RESP_ERR_INVALID_PARAMETER, 0)
                    } else {
                        let mut out = vec![0u8; CTRL_HDR_SIZE + data.len()];
                        out[0..4].copy_from_slice(&RESP_OK_CAPSET.to_le_bytes());
                        out[CTRL_HDR_SIZE..].copy_from_slice(&data);
                        out
                    }
                } else {
                    make_hdr(RESP_ERR_UNSPEC, 0)
                }
            }
            CMD_RESOURCE_CREATE_2D if req.len() >= CTRL_HDR_SIZE + 16 => {
                let res_id = read_u32_le(req, CTRL_HDR_SIZE);
                let format = read_u32_le(req, CTRL_HDR_SIZE + 4);
                let width = read_u32_le(req, CTRL_HDR_SIZE + 8);
                let height = read_u32_le(req, CTRL_HDR_SIZE + 12);
                if res_id == 0 || width == 0 || height == 0 || width > 8192 || height > 8192 {
                    make_hdr(RESP_ERR_INVALID_PARAMETER, 0)
                } else {
                    let Some(byte_len) = (width as usize)
                        .checked_mul(height as usize)
                        .and_then(|n| n.checked_mul(4))
                    else {
                        return (make_hdr(RESP_ERR_INVALID_PARAMETER, 0), false);
                    };
                    let prev_len = self.resources_2d.get(&res_id).map_or(0, |r| r.pixels.len());
                    let next_total = self
                        .total_resource_bytes
                        .saturating_sub(prev_len)
                        .saturating_add(byte_len);
                    if next_total > MAX_TOTAL_GPU_RESOURCE_BYTES {
                        make_hdr(RESP_ERR_UNSPEC, 0)
                    } else {
                        let mut pixels = Vec::new();
                        if pixels.try_reserve_exact(byte_len).is_err() {
                            make_hdr(RESP_ERR_UNSPEC, 0)
                        } else {
                            pixels.resize(byte_len, 0);
                            self.total_resource_bytes = next_total;
                            self.resources_2d.insert(
                                res_id,
                                GpuResource2D {
                                    width,
                                    height,
                                    format,
                                    pixels,
                                    backing: Vec::new(),
                                },
                            );
                            make_hdr(RESP_OK_NODATA, 0)
                        }
                    }
                }
            }
            CMD_RESOURCE_CREATE_3D if req.len() >= CTRL_HDR_SIZE + 44 => {
                is_3d_cmd = true;
                let res_id = read_u32_le(req, CTRL_HDR_SIZE);
                let target = read_u32_le(req, CTRL_HDR_SIZE + 4);
                let format = read_u32_le(req, CTRL_HDR_SIZE + 8);
                let bind = read_u32_le(req, CTRL_HDR_SIZE + 12);
                let width = read_u32_le(req, CTRL_HDR_SIZE + 16);
                let height = read_u32_le(req, CTRL_HDR_SIZE + 20);
                let depth = read_u32_le(req, CTRL_HDR_SIZE + 24);
                let array_size = read_u32_le(req, CTRL_HDR_SIZE + 28);
                let last_level = read_u32_le(req, CTRL_HDR_SIZE + 32);
                let nr_samples = read_u32_le(req, CTRL_HDR_SIZE + 36);
                let res_flags = read_u32_le(req, CTRL_HDR_SIZE + 40);
                if let Some(virgl) = &self.virgl {
                    let args = VirglResourceCreateArgs {
                        handle: res_id,
                        target,
                        format,
                        bind,
                        width,
                        height,
                        depth,
                        array_size,
                        last_level,
                        nr_samples,
                        flags: res_flags,
                    };
                    if virgl.resource_create_3d(args).is_ok() {
                        self.resources_3d.insert(
                            res_id,
                            GpuResource3D {
                                width,
                                height,
                                fourcc: virtio_format_to_fourcc(format),
                                stride: width.saturating_mul(4),
                                offset: 0,
                                _iovecs: None,
                                mapped_blob: None,
                            },
                        );
                        make_hdr(RESP_OK_NODATA, 0)
                    } else {
                        make_hdr(RESP_ERR_INVALID_PARAMETER, 0)
                    }
                } else {
                    make_hdr(RESP_ERR_UNSPEC, 0)
                }
            }
            CMD_RESOURCE_CREATE_BLOB if req.len() >= CTRL_HDR_SIZE + 32 => {
                is_3d_cmd = true;
                let res_id = read_u32_le(req, CTRL_HDR_SIZE);
                let blob_mem = read_u32_le(req, CTRL_HDR_SIZE + 4);
                let blob_flags = read_u32_le(req, CTRL_HDR_SIZE + 8);
                let nr_entries = read_u32_le(req, CTRL_HDR_SIZE + 12) as usize;
                let blob_id = read_u64_le(req, CTRL_HDR_SIZE + 16);
                let size = read_u64_le(req, CTRL_HDR_SIZE + 24);
                if let Some(virgl) = &self.virgl {
                    let iovecs = if nr_entries > 0 {
                        Self::translate_guest_iovecs(&req[CTRL_HDR_SIZE + 32..], nr_entries, mem)
                    } else {
                        None
                    };
                    let (iov_ptr, num_iovs) = match &iovecs {
                        Some(v) => (v.0.as_ptr(), v.0.len() as u32),
                        None => (std::ptr::null(), 0),
                    };
                    let args = VirglResourceCreateBlobArgs {
                        res_handle: res_id,
                        ctx_id,
                        blob_mem,
                        blob_flags,
                        blob_id,
                        size,
                        iovecs: iov_ptr,
                        num_iovs,
                    };
                    // SAFETY: `iovecs` is stored inside `GpuResource3D` until unref.
                    if unsafe { virgl.resource_create_blob(&args) }.is_ok() {
                        self.resources_3d.insert(
                            res_id,
                            GpuResource3D {
                                width: 0,
                                height: 0,
                                fourcc: DRM_FORMAT_XRGB8888,
                                stride: 0,
                                offset: 0,
                                _iovecs: iovecs,
                                mapped_blob: None,
                            },
                        );
                        make_hdr(RESP_OK_NODATA, 0)
                    } else {
                        make_hdr(RESP_ERR_INVALID_PARAMETER, 0)
                    }
                } else {
                    make_hdr(RESP_ERR_UNSPEC, 0)
                }
            }
            CMD_RESOURCE_UNREF if req.len() >= CTRL_HDR_SIZE + 4 => {
                let res_id = read_u32_le(req, CTRL_HDR_SIZE);
                if let Some(old) = self.resources_2d.remove(&res_id) {
                    self.total_resource_bytes =
                        self.total_resource_bytes.saturating_sub(old.pixels.len());
                }
                if self.resources_3d.contains_key(&res_id) {
                    is_3d_cmd = true;
                    if self.unmap_blob_resource(res_id).is_err() {
                        return (make_hdr(RESP_ERR_UNSPEC, 0), false);
                    }
                    if let Some(virgl) = &self.virgl {
                        virgl.resource_detach_iov(res_id);
                        virgl.resource_unref(res_id);
                    }
                    self.resources_3d.remove(&res_id);
                }
                if self.scanout_resource_id == res_id {
                    self.scanout_resource_id = 0;
                    self.scanout_rect = None;
                    self.scanout_dmabuf_exported_id = None;
                    *self
                        .active_3d_scanout
                        .lock()
                        .unwrap_or_else(|e| e.into_inner()) = None;
                    self.emit(GpuDisplayEvent::Disabled);
                }
                make_hdr(RESP_OK_NODATA, 0)
            }
            CMD_SET_SCANOUT if req.len() >= CTRL_HDR_SIZE + 24 => {
                let rx = read_u32_le(req, CTRL_HDR_SIZE);
                let ry = read_u32_le(req, CTRL_HDR_SIZE + 4);
                let rw = read_u32_le(req, CTRL_HDR_SIZE + 8);
                let rh = read_u32_le(req, CTRL_HDR_SIZE + 12);
                let scanout_id = read_u32_le(req, CTRL_HDR_SIZE + 16);
                let res_id = read_u32_le(req, CTRL_HDR_SIZE + 20);
                if scanout_id == 0 {
                    self.scanout_resource_id = res_id;
                    if res_id == 0 {
                        self.scanout_rect = None;
                        self.scanout_dmabuf_exported_id = None;
                        *self
                            .active_3d_scanout
                            .lock()
                            .unwrap_or_else(|e| e.into_inner()) = None;
                        self.emit(GpuDisplayEvent::Disabled);
                    } else {
                        self.scanout_rect = (rw > 0 && rh > 0).then_some(DamageRect {
                            x: rx,
                            y: ry,
                            width: rw,
                            height: rh,
                        });
                        if self.resources_3d.contains_key(&res_id) {
                            is_3d_cmd = true;
                            let _ = self.export_and_emit_dmabuf(res_id);
                        }
                    }
                }
                make_hdr(RESP_OK_NODATA, 0)
            }
            CMD_SET_SCANOUT_BLOB if req.len() >= CTRL_HDR_SIZE + 72 => {
                is_3d_cmd = true;
                let scanout_id = read_u32_le(req, CTRL_HDR_SIZE + 16);
                let res_id = read_u32_le(req, CTRL_HDR_SIZE + 20);
                let width = read_u32_le(req, CTRL_HDR_SIZE + 24);
                let height = read_u32_le(req, CTRL_HDR_SIZE + 28);
                let format = read_u32_le(req, CTRL_HDR_SIZE + 32);
                let stride0 = read_u32_le(req, CTRL_HDR_SIZE + 40);
                let offset0 = read_u32_le(req, CTRL_HDR_SIZE + 56);
                if scanout_id == 0 {
                    self.scanout_resource_id = res_id;
                    if res_id == 0 {
                        self.scanout_dmabuf_exported_id = None;
                        self.emit(GpuDisplayEvent::Disabled);
                    } else if let Some(res) = self.resources_3d.get_mut(&res_id) {
                        res.width = width;
                        res.height = height;
                        res.fourcc = virtio_format_to_fourcc(format);
                        res.stride = stride0;
                        res.offset = offset0;
                        self.surface.record_damage(
                            width,
                            height,
                            vec![DamageRect {
                                x: 0,
                                y: 0,
                                width,
                                height,
                            }],
                        );
                        let _ = self.export_and_emit_dmabuf(res_id);
                    }
                }
                make_hdr(RESP_OK_NODATA, 0)
            }
            CMD_RESOURCE_ATTACH_BACKING if req.len() >= CTRL_HDR_SIZE + 8 => {
                let res_id = read_u32_le(req, CTRL_HDR_SIZE);
                let nr_entries = read_u32_le(req, CTRL_HDR_SIZE + 4) as usize;
                let entries_slice = &req[CTRL_HDR_SIZE + 8..];
                if let Some(res) = self.resources_2d.get_mut(&res_id) {
                    res.backing.clear();
                    for i in 0..nr_entries {
                        let off = i * 16;
                        if off + 16 > entries_slice.len() {
                            break;
                        }
                        res.backing.push(BackingEntry {
                            addr: read_u64_le(entries_slice, off),
                            length: read_u32_le(entries_slice, off + 8),
                        });
                    }
                    make_hdr(RESP_OK_NODATA, 0)
                } else if self.resources_3d.contains_key(&res_id) {
                    is_3d_cmd = true;
                    if let (Some(virgl), Some(mut iovs)) = (
                        &self.virgl,
                        Self::translate_guest_iovecs(entries_slice, nr_entries, mem),
                    ) {
                        // SAFETY: `iovs` is stored inside `GpuResource3D` until detached/unref'd.
                        if unsafe {
                            virgl.resource_attach_iov(res_id, iovs.0.as_mut_ptr(), iovs.0.len())
                        }
                        .is_ok()
                        {
                            if let Some(r) = self.resources_3d.get_mut(&res_id) {
                                r._iovecs = Some(iovs);
                            }
                            make_hdr(RESP_OK_NODATA, 0)
                        } else {
                            make_hdr(RESP_ERR_INVALID_PARAMETER, 0)
                        }
                    } else {
                        make_hdr(RESP_ERR_INVALID_PARAMETER, 0)
                    }
                } else {
                    make_hdr(RESP_ERR_INVALID_RESOURCE_ID, 0)
                }
            }
            CMD_RESOURCE_DETACH_BACKING if req.len() >= CTRL_HDR_SIZE + 4 => {
                let res_id = read_u32_le(req, CTRL_HDR_SIZE);
                if let Some(res) = self.resources_2d.get_mut(&res_id) {
                    res.backing.clear();
                    make_hdr(RESP_OK_NODATA, 0)
                } else if let Some(res) = self.resources_3d.get_mut(&res_id) {
                    is_3d_cmd = true;
                    if let Some(virgl) = &self.virgl {
                        virgl.resource_detach_iov(res_id);
                    }
                    res._iovecs = None;
                    make_hdr(RESP_OK_NODATA, 0)
                } else {
                    make_hdr(RESP_ERR_INVALID_RESOURCE_ID, 0)
                }
            }
            CMD_TRANSFER_TO_HOST_2D if req.len() >= CTRL_HDR_SIZE + 28 => {
                let rx = read_u32_le(req, CTRL_HDR_SIZE);
                let ry = read_u32_le(req, CTRL_HDR_SIZE + 4);
                let rw = read_u32_le(req, CTRL_HDR_SIZE + 8);
                let rh = read_u32_le(req, CTRL_HDR_SIZE + 12);
                let offset = read_u64_le(req, CTRL_HDR_SIZE + 16);
                let res_id = read_u32_le(req, CTRL_HDR_SIZE + 24);
                if let Some(res) = self.resources_2d.get_mut(&res_id) {
                    transfer_to_host_2d(res, rx, ry, rw, rh, offset, mem);
                    make_hdr(RESP_OK_NODATA, 0)
                } else if self.resources_3d.contains_key(&res_id) {
                    is_3d_cmd = true;
                    if let Some(virgl) = &self.virgl {
                        let box_ = VirglBox {
                            x: rx,
                            y: ry,
                            z: 0,
                            w: rw,
                            h: rh,
                            d: 1,
                        };
                        let _ = virgl.transfer_to_host_3d(res_id, ctx_id, 0, 0, 0, box_, offset);
                        make_hdr(RESP_OK_NODATA, 0)
                    } else {
                        make_hdr(RESP_ERR_UNSPEC, 0)
                    }
                } else {
                    make_hdr(RESP_ERR_INVALID_RESOURCE_ID, 0)
                }
            }
            CMD_TRANSFER_TO_HOST_3D if req.len() >= CTRL_HDR_SIZE + 48 => {
                is_3d_cmd = true;
                let box_ = read_virgl_box(req, CTRL_HDR_SIZE);
                let offset = read_u64_le(req, CTRL_HDR_SIZE + 24);
                let res_id = read_u32_le(req, CTRL_HDR_SIZE + 32);
                let level = read_u32_le(req, CTRL_HDR_SIZE + 36);
                let stride = read_u32_le(req, CTRL_HDR_SIZE + 40);
                let layer_stride = read_u32_le(req, CTRL_HDR_SIZE + 44);
                if let Some(virgl) = &self.virgl {
                    if virgl
                        .transfer_to_host_3d(
                            res_id,
                            ctx_id,
                            level,
                            stride,
                            layer_stride,
                            box_,
                            offset,
                        )
                        .is_ok()
                    {
                        make_hdr(RESP_OK_NODATA, 0)
                    } else {
                        make_hdr(RESP_ERR_INVALID_PARAMETER, 0)
                    }
                } else {
                    make_hdr(RESP_ERR_UNSPEC, 0)
                }
            }
            CMD_TRANSFER_FROM_HOST_3D if req.len() >= CTRL_HDR_SIZE + 48 => {
                is_3d_cmd = true;
                let box_ = read_virgl_box(req, CTRL_HDR_SIZE);
                let offset = read_u64_le(req, CTRL_HDR_SIZE + 24);
                let res_id = read_u32_le(req, CTRL_HDR_SIZE + 32);
                let level = read_u32_le(req, CTRL_HDR_SIZE + 36);
                let stride = read_u32_le(req, CTRL_HDR_SIZE + 40);
                let layer_stride = read_u32_le(req, CTRL_HDR_SIZE + 44);
                if let Some(virgl) = &self.virgl {
                    if virgl
                        .transfer_from_host_3d(
                            res_id,
                            ctx_id,
                            level,
                            stride,
                            layer_stride,
                            box_,
                            offset,
                        )
                        .is_ok()
                    {
                        make_hdr(RESP_OK_NODATA, 0)
                    } else {
                        make_hdr(RESP_ERR_INVALID_PARAMETER, 0)
                    }
                } else {
                    make_hdr(RESP_ERR_UNSPEC, 0)
                }
            }
            CMD_SUBMIT_3D if req.len() >= CTRL_HDR_SIZE + 8 => {
                is_3d_cmd = true;
                let size = read_u32_le(req, CTRL_HDR_SIZE) as usize;
                let payload_start = CTRL_HDR_SIZE + 8;
                if let Some(virgl) = &self.virgl
                    && payload_start + size <= req.len()
                {
                    if virgl
                        .submit_cmd(ctx_id, &req[payload_start..payload_start + size])
                        .is_ok()
                    {
                        make_hdr(RESP_OK_NODATA, 0)
                    } else {
                        make_hdr(RESP_ERR_INVALID_PARAMETER, 0)
                    }
                } else {
                    make_hdr(RESP_ERR_INVALID_PARAMETER, 0)
                }
            }
            CMD_CTX_CREATE if req.len() >= CTRL_HDR_SIZE + 8 => {
                is_3d_cmd = true;
                let nlen = (read_u32_le(req, CTRL_HDR_SIZE) as usize).min(64);
                let context_init = read_u32_le(req, CTRL_HDR_SIZE + 4);
                let name_end = (CTRL_HDR_SIZE + 8 + nlen).min(req.len());
                let name = &req[CTRL_HDR_SIZE + 8..name_end];
                if let Some(virgl) = &self.virgl {
                    if virgl.context_create(ctx_id, context_init, name).is_ok() {
                        make_hdr(RESP_OK_NODATA, 0)
                    } else {
                        make_hdr(RESP_ERR_INVALID_CONTEXT_ID, 0)
                    }
                } else {
                    make_hdr(RESP_ERR_UNSPEC, 0)
                }
            }
            CMD_CTX_DESTROY => {
                is_3d_cmd = true;
                if let Some(virgl) = &self.virgl {
                    virgl.context_destroy(ctx_id);
                    make_hdr(RESP_OK_NODATA, 0)
                } else {
                    make_hdr(RESP_ERR_UNSPEC, 0)
                }
            }
            CMD_CTX_ATTACH_RESOURCE if req.len() >= CTRL_HDR_SIZE + 4 => {
                is_3d_cmd = true;
                let res_id = read_u32_le(req, CTRL_HDR_SIZE);
                if let Some(virgl) = &self.virgl {
                    virgl.ctx_attach_resource(ctx_id, res_id);
                    make_hdr(RESP_OK_NODATA, 0)
                } else {
                    make_hdr(RESP_ERR_UNSPEC, 0)
                }
            }
            CMD_CTX_DETACH_RESOURCE if req.len() >= CTRL_HDR_SIZE + 4 => {
                is_3d_cmd = true;
                let res_id = read_u32_le(req, CTRL_HDR_SIZE);
                if let Some(virgl) = &self.virgl {
                    virgl.ctx_detach_resource(ctx_id, res_id);
                    make_hdr(RESP_OK_NODATA, 0)
                } else {
                    make_hdr(RESP_ERR_UNSPEC, 0)
                }
            }
            CMD_RESOURCE_MAP_BLOB if req.len() >= CTRL_HDR_SIZE + 16 => {
                is_3d_cmd = true;
                let res_id = read_u32_le(req, CTRL_HDR_SIZE);
                let offset = read_u64_le(req, CTRL_HDR_SIZE + 8);
                self.handle_map_blob(res_id, offset)
            }
            CMD_RESOURCE_UNMAP_BLOB if req.len() >= CTRL_HDR_SIZE + 4 => {
                is_3d_cmd = true;
                let res_id = read_u32_le(req, CTRL_HDR_SIZE);
                if self.resources_3d.contains_key(&res_id) {
                    if self.unmap_blob_resource(res_id).is_ok() {
                        make_hdr(RESP_OK_NODATA, 0)
                    } else {
                        make_hdr(RESP_ERR_UNSPEC, 0)
                    }
                } else {
                    make_hdr(RESP_ERR_INVALID_RESOURCE_ID, 0)
                }
            }
            CMD_RESOURCE_FLUSH if req.len() >= CTRL_HDR_SIZE + 20 => {
                let rx = read_u32_le(req, CTRL_HDR_SIZE);
                let ry = read_u32_le(req, CTRL_HDR_SIZE + 4);
                let rw = read_u32_le(req, CTRL_HDR_SIZE + 8);
                let rh = read_u32_le(req, CTRL_HDR_SIZE + 12);
                let res_id = read_u32_le(req, CTRL_HDR_SIZE + 16);
                if let Some(res) = self.resources_2d.get(&res_id) {
                    if res_id == self.scanout_resource_id {
                        *self
                            .active_3d_scanout
                            .lock()
                            .unwrap_or_else(|e| e.into_inner()) = None;
                        // Crop to the guest's `SET_SCANOUT` rectangle so padded backing
                        // buffers (e.g. GNOME's 1280×832 tile-aligned dumb buffer for a
                        // 1280×800 scanout) never leak uninitialized bottom padding rows.
                        let (sx, sy, sw, sh) = match self.scanout_rect {
                            Some(sr) => {
                                let x = sr.x.min(res.width);
                                let y = sr.y.min(res.height);
                                let w = sr.width.min(res.width.saturating_sub(x));
                                let h = sr.height.min(res.height.saturating_sub(y));
                                if w > 0 && h > 0 {
                                    (x, y, w, h)
                                } else {
                                    (0, 0, res.width, res.height)
                                }
                            }
                            None => (0, 0, res.width, res.height),
                        };
                        let x0 = rx.max(sx);
                        let y0 = ry.max(sy);
                        let x1 = rx.saturating_add(rw).min(sx.saturating_add(sw));
                        let y1 = ry.saturating_add(rh).min(sy.saturating_add(sh));
                        if x1 > x0 && y1 > y0 {
                            let rect = DamageRect {
                                x: x0 - sx,
                                y: y0 - sy,
                                width: x1 - x0,
                                height: y1 - y0,
                            };
                            self.surface.publish_scanout_damage(
                                sw,
                                sh,
                                &res.pixels,
                                res.width,
                                sx,
                                sy,
                                rect,
                            );
                            Self::sync_scanout_memfd(
                                &mut self.scanout_dmabuf_exported_id,
                                &mut self.scanout_memfd,
                                self.event_sink.as_ref(),
                                sw,
                                sh,
                                &res.pixels,
                                res.width,
                                sx,
                                sy,
                                rect,
                            );
                        }
                    }
                    make_hdr(RESP_OK_NODATA, 0)
                } else if let Some(res) = self.resources_3d.get(&res_id) {
                    is_3d_cmd = true;
                    if res_id == self.scanout_resource_id {
                        let rect = DamageRect {
                            x: rx,
                            y: ry,
                            width: rw,
                            height: rh,
                        };
                        let sw = if res.width > 0 { res.width } else { self.width };
                        let sh = if res.height > 0 {
                            res.height
                        } else {
                            self.height
                        };
                        self.surface.record_damage(sw, sh, vec![rect]);
                        if self.scanout_dmabuf_exported_id != Some(res_id) {
                            let _ = self.export_and_emit_dmabuf(res_id);
                        }
                        self.emit(GpuDisplayEvent::Damage(rect));
                    }
                    make_hdr(RESP_OK_NODATA, 0)
                } else {
                    make_hdr(RESP_ERR_INVALID_RESOURCE_ID, 0)
                }
            }
            CMD_UPDATE_CURSOR if req.len() >= CTRL_HDR_SIZE + 32 => {
                let x = read_u32_le(req, CTRL_HDR_SIZE + 4) as i32;
                let y = read_u32_le(req, CTRL_HDR_SIZE + 8) as i32;
                let res_id = read_u32_le(req, CTRL_HDR_SIZE + 16);
                let hot_x = read_u32_le(req, CTRL_HDR_SIZE + 20) as i32;
                let hot_y = read_u32_le(req, CTRL_HDR_SIZE + 24) as i32;
                if res_id == 0 {
                    self.cursor_visible = false;
                    self.emit(GpuDisplayEvent::CursorMove {
                        x,
                        y,
                        visible: false,
                    });
                } else if let Some(res) = self.resources_2d.get(&res_id) {
                    self.cursor_visible = true;
                    let (w, h, rgba) = (res.width, res.height, res.pixels.clone());
                    self.emit(GpuDisplayEvent::CursorDefine {
                        width: w,
                        height: h,
                        hot_x,
                        hot_y,
                        rgba,
                    });
                    self.emit(GpuDisplayEvent::CursorMove {
                        x,
                        y,
                        visible: true,
                    });
                } else if let Some((w, h, rgba)) =
                    self.virgl.as_ref().and_then(|v| v.get_cursor_rgba(res_id))
                {
                    self.cursor_visible = true;
                    self.emit(GpuDisplayEvent::CursorDefine {
                        width: w,
                        height: h,
                        hot_x,
                        hot_y,
                        rgba,
                    });
                    self.emit(GpuDisplayEvent::CursorMove {
                        x,
                        y,
                        visible: true,
                    });
                }
                make_hdr(RESP_OK_NODATA, 0)
            }
            CMD_MOVE_CURSOR if req.len() >= CTRL_HDR_SIZE + 16 => {
                let x = read_u32_le(req, CTRL_HDR_SIZE + 4) as i32;
                let y = read_u32_le(req, CTRL_HDR_SIZE + 8) as i32;
                self.emit(GpuDisplayEvent::CursorMove {
                    x,
                    y,
                    visible: self.cursor_visible,
                });
                make_hdr(RESP_OK_NODATA, 0)
            }
            _ => make_hdr(RESP_ERR_UNSPEC, 0),
        };

        // Echo fence bit + fence_id + ctx_id + ring_idx if VIRTIO_GPU_FLAG_FENCE (bit 0) was set.
        let fenced = (flags & VIRTIO_GPU_FLAG_FENCE) != 0;
        if fenced && resp.len() >= CTRL_HDR_SIZE {
            resp[4..8].copy_from_slice(
                &(flags & (VIRTIO_GPU_FLAG_FENCE | VIRTIO_GPU_FLAG_INFO_RING_IDX)).to_le_bytes(),
            );
            resp[8..16].copy_from_slice(&fence_id.to_le_bytes());
            resp[16..20].copy_from_slice(&ctx_id.to_le_bytes());
            resp[20] = ring_idx as u8;
        }

        // Only defer completion for async GPU fence retirement when 3D is active and the
        // command actually targets the 3D renderer.
        let defer_fence = fenced && is_3d_cmd && self.virgl.is_some();
        if self.trace_gpu && cmd_type != CMD_RESOURCE_FLUSH && cmd_type != CMD_TRANSFER_TO_HOST_2D {
            let resp_type = if resp.len() >= 4 {
                read_u32_le(&resp, 0)
            } else {
                0
            };
            eprintln!(
                "[virtio-gpu] cmd=0x{cmd_type:04x} flags=0x{flags:x} ctx={ctx_id} fence={fence_id} -> resp=0x{resp_type:04x} defer={defer_fence}"
            );
        }
        (resp, defer_fence)
    }

    fn handle_map_blob(&mut self, res_id: u32, offset: u64) -> Vec<u8> {
        if !self.resources_3d.contains_key(&res_id) {
            return make_hdr(RESP_ERR_INVALID_RESOURCE_ID, 0);
        }
        // Unmap any existing KVM slot + virgl mapping before replacing it.
        if self
            .resources_3d
            .get(&res_id)
            .is_some_and(|r| r.mapped_blob.is_some())
            && self.unmap_blob_resource(res_id).is_err()
        {
            return make_hdr(RESP_ERR_UNSPEC, 0);
        }
        let (Some(virgl), Some(cfg)) = (&self.virgl, &self.gpu_3d) else {
            return make_hdr(RESP_ERR_UNSPEC, 0);
        };
        let shm_base = cfg.shm_base_gpa.load(Ordering::Acquire);
        if shm_base == 0 || (offset & 0xfff) != 0 || offset >= cfg.shm_size {
            return make_hdr(RESP_ERR_INVALID_PARAMETER, 0);
        }
        let Ok((host_ptr, size, map_info)) = virgl.resource_map(res_id) else {
            return make_hdr(RESP_ERR_UNSPEC, 0);
        };
        let Some(aligned_size) = size.checked_add(0xfff).map(|s| s & !0xfff) else {
            let _ = virgl.resource_unmap(res_id);
            return make_hdr(RESP_ERR_INVALID_PARAMETER, 0);
        };
        if aligned_size == 0
            || offset
                .checked_add(aligned_size)
                .is_none_or(|end| end > cfg.shm_size)
        {
            let _ = virgl.resource_unmap(res_id);
            return make_hdr(RESP_ERR_INVALID_PARAMETER, 0);
        }
        let Some(gpa) = shm_base.checked_add(offset) else {
            let _ = virgl.resource_unmap(res_id);
            return make_hdr(RESP_ERR_INVALID_PARAMETER, 0);
        };
        // SAFETY: `host_ptr` remains mapped by `virglrenderer` until `unmap_blob_resource`
        // successfully unmaps `lease` from KVM first and then calls `virgl.resource_unmap`.
        let Ok(lease) = (unsafe {
            cfg.kvm_slots
                .map_region(gpa, host_ptr as u64, aligned_size, false)
        }) else {
            let _ = virgl.resource_unmap(res_id);
            return make_hdr(RESP_ERR_UNSPEC, 0);
        };
        if let Some(res) = self.resources_3d.get_mut(&res_id) {
            res.mapped_blob = Some(MappedBlob { lease });
        }
        let mut out = vec![0u8; CTRL_HDR_SIZE + 8];
        out[0..4].copy_from_slice(&RESP_OK_MAP_INFO.to_le_bytes());
        out[CTRL_HDR_SIZE..CTRL_HDR_SIZE + 4].copy_from_slice(&map_info.to_le_bytes());
        out
    }

    fn drain_retired_fences(&mut self, ctrlq: &mut VirtQueue, mem: &DmaMemory) -> bool {
        let Some(virgl) = &self.virgl else {
            return false;
        };
        let retired = virgl.poll_fences();
        if retired.is_empty() || self.pending_fences.is_empty() {
            return false;
        }
        let mut completed_any = false;
        let mut i = 0;
        while i < self.pending_fences.len() {
            let pf = &self.pending_fences[i];
            let is_done = retired.iter().any(|r| {
                r.ctx_id == pf.ctx_id && r.ring_idx == pf.ring_idx && pf.fence_id <= r.fence_id
            });
            if is_done {
                let done = self.pending_fences.remove(i);
                let written = write_to_descs(&done.resp_descs, &done.resp_bytes, mem).unwrap_or(0);
                if ctrlq.push_used(mem, done.head, written).unwrap_or(false) {
                    completed_any = true;
                }
            } else {
                i += 1;
            }
        }
        completed_any
    }
}

impl VirtioDevice for VirtioGpu {
    fn device_id(&self) -> u32 {
        VIRTIO_DEVICE_GPU
    }

    fn features(&self) -> u64 {
        let mut f = VIRTIO_F_VERSION_1 | VIRTIO_GPU_F_EDID;
        if let Some(virgl) = &self.virgl {
            f |= VIRTIO_GPU_F_VIRGL;
            if virgl.supports_blob() {
                f |= VIRTIO_GPU_F_RESOURCE_BLOB;
            }
            if virgl.supports_context_init() {
                f |= VIRTIO_GPU_F_CONTEXT_INIT;
            }
        }
        f
    }

    fn queue_max_sizes(&self) -> &[u16] {
        &[256, 64]
    }

    fn config_read(&self, offset: u64, data: &mut [u8]) {
        let mut cfg = [0u8; 16];
        cfg[0..4].copy_from_slice(&self.events_read.to_le_bytes());
        // offset 4..8: events_clear (write-only)
        // offset 8..12: num_scanouts = 1
        cfg[8..12].copy_from_slice(&1u32.to_le_bytes());
        // offset 12..16: num_capsets
        let num_capsets = self.virgl.as_ref().map_or(0, |v| v.capsets().len() as u32);
        cfg[12..16].copy_from_slice(&num_capsets.to_le_bytes());
        let off = offset as usize;
        for (i, dst) in data.iter_mut().enumerate() {
            *dst = cfg.get(off + i).copied().unwrap_or(0);
        }
    }

    fn config_write(&mut self, offset: u64, data: &[u8]) {
        if offset == 4 && data.len() >= 4 {
            let clear = read_u32_le(data, 0);
            self.events_read &= !clear;
        }
    }

    fn reset(&mut self) {
        if self.unmap_all_blobs().is_ok()
            && let Some(virgl) = &self.virgl
        {
            virgl.reset();
        }
        self.resources_2d.clear();
        self.resources_3d.clear();
        self.pending_fences.clear();
        self.total_resource_bytes = 0;
        self.scanout_resource_id = 0;
        self.scanout_rect = None;
        self.scanout_dmabuf_exported_id = None;
        *self
            .active_3d_scanout
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = None;
        self.scanout_memfd = None;
        self.events_read = 0;
        self.cursor_visible = false;
    }

    fn host_wake_fd(&self) -> Option<RawFd> {
        Some(self.wake_fd.as_raw_fd())
    }

    fn extra_poll_fds(&self) -> Vec<RawFd> {
        self.virgl
            .as_ref()
            .and_then(VirglRenderer::poll_fd)
            .into_iter()
            .collect()
    }

    fn poll_host_events(
        &mut self,
        queues: &mut [VirtQueue],
        mem: &DmaMemory,
    ) -> Result<HostEventWake> {
        let mut wake = HostEventWake::default();

        if let Some(ctrlq) = queues.first_mut()
            && self.drain_retired_fences(ctrlq, mem)
        {
            wake.queue_irqs |= 1 << 0;
        }

        let next = self
            .pending_resize
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
        if let Some((w, h)) = next
            && (w != self.width || h != self.height)
        {
            self.width = w;
            self.height = h;
            self.events_read |= VIRTIO_GPU_EVENT_DISPLAY;
            wake.config_changed = true;
        }
        Ok(wake)
    }

    fn process_queue(
        &mut self,
        queue_idx: usize,
        queue: &mut VirtQueue,
        mem: &DmaMemory,
    ) -> Result<bool> {
        let mut notified = false;
        while let Some(chain) = queue.pop_validated(mem, QueueLimits::DATA_16M)? {
            let req_buf = chain.read_all(mem)?;
            let head = chain.head;
            let resp_descs = chain.writable;

            let (mut resp, defer_fence) = self.handle_ctrl(&req_buf, mem);
            if defer_fence
                && queue_idx == 0
                && req_buf.len() >= CTRL_HDR_SIZE
                && let Some(virgl) = &self.virgl
            {
                let flags = read_u32_le(&req_buf, 4);
                let fence_id = read_u64_le(&req_buf, 8);
                let ctx_id = read_u32_le(&req_buf, 16);
                let ring_idx = if (flags & VIRTIO_GPU_FLAG_INFO_RING_IDX) != 0 {
                    Some(u32::from(req_buf[20]))
                } else {
                    None
                };
                if virgl.create_fence(fence_id, ctx_id, ring_idx).is_ok() {
                    self.pending_fences.push(PendingFence {
                        head,
                        resp_descs,
                        resp_bytes: resp,
                        ctx_id: if ring_idx.is_some() { ctx_id } else { 0 },
                        ring_idx: ring_idx.unwrap_or(0),
                        fence_id,
                    });
                    continue;
                }
                // Do not silently turn a failed fence creation into an immediate success.
                resp = make_hdr(RESP_ERR_UNSPEC, 0);
            }

            let written = write_to_descs(&resp_descs, &resp, mem).unwrap_or(0);
            if queue.push_used(mem, head, written)? {
                notified = true;
            }
        }

        if queue_idx == 0 && self.drain_retired_fences(queue, mem) {
            notified = true;
        }
        Ok(notified)
    }
}

fn virtio_format_to_fourcc(format: u32) -> u32 {
    match format {
        FORMAT_B8G8R8A8_UNORM => DRM_FORMAT_ARGB8888,
        FORMAT_B8G8R8X8_UNORM => DRM_FORMAT_XRGB8888,
        FORMAT_R8G8B8A8_UNORM => DRM_FORMAT_ABGR8888,
        FORMAT_R8G8B8X8_UNORM => DRM_FORMAT_XBGR8888,
        _ => DRM_FORMAT_XRGB8888,
    }
}

fn read_virgl_box(buf: &[u8], off: usize) -> VirglBox {
    VirglBox {
        x: read_u32_le(buf, off),
        y: read_u32_le(buf, off + 4),
        z: read_u32_le(buf, off + 8),
        w: read_u32_le(buf, off + 12),
        h: read_u32_le(buf, off + 16),
        d: read_u32_le(buf, off + 20),
    }
}

/// Generates a standards-compliant 128-byte EDID 1.4 block for `(width, height)` at 60 Hz.
pub fn generate_edid_1_4(width: u32, height: u32) -> [u8; 128] {
    let w = width.clamp(64, 4095);
    let h = height.clamp(64, 4095);
    let mut edid = [0u8; 128];

    edid[0..8].copy_from_slice(&[0x00, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0x00]);
    edid[8] = 0x0e;
    edid[9] = 0x43;
    edid[10] = 0x01;
    edid[11] = 0x00;
    edid[16] = 1;
    edid[17] = 36;
    edid[18] = 1;
    edid[19] = 4;
    edid[20] = 0xa5;
    edid[21] = ((w * 254) / 9600).clamp(1, 255) as u8;
    edid[22] = ((h * 254) / 9600).clamp(1, 255) as u8;
    edid[23] = 120;
    edid[24] = 0x06;
    edid[25..35].copy_from_slice(&[0xee, 0x91, 0xa3, 0x54, 0x4c, 0x99, 0x26, 0x0f, 0x50, 0x54]);

    let hblank: u32 = 160;
    let vblank: u32 = 45;
    let htotal = w + hblank;
    let vtotal = h + vblank;
    let pclk_10khz = ((u64::from(htotal) * u64::from(vtotal) * 60) / 10_000).clamp(1, 65535) as u16;
    let d1 = 54;
    edid[d1..d1 + 2].copy_from_slice(&pclk_10khz.to_le_bytes());
    edid[d1 + 2] = (w & 0xff) as u8;
    edid[d1 + 3] = (hblank & 0xff) as u8;
    edid[d1 + 4] = (((w >> 8) & 0x0f) << 4 | ((hblank >> 8) & 0x0f)) as u8;
    edid[d1 + 5] = (h & 0xff) as u8;
    edid[d1 + 6] = (vblank & 0xff) as u8;
    edid[d1 + 7] = (((h >> 8) & 0x0f) << 4 | ((vblank >> 8) & 0x0f)) as u8;
    edid[d1 + 8] = 48;
    edid[d1 + 9] = 32;
    edid[d1 + 10] = (3 << 4) | 6;
    edid[d1 + 11] = 0;
    let w_mm = ((w * 254) / 960).min(4095);
    let h_mm = ((h * 254) / 960).min(4095);
    edid[d1 + 12] = (w_mm & 0xff) as u8;
    edid[d1 + 13] = (h_mm & 0xff) as u8;
    edid[d1 + 14] = (((w_mm >> 8) & 0x0f) << 4 | ((h_mm >> 8) & 0x0f)) as u8;
    edid[d1 + 17] = 0x1e;

    let d2 = 72;
    edid[d2 + 3] = 0xfc;
    edid[d2 + 5..d2 + 18].copy_from_slice(b"Crucible\n    ");

    let d3 = 90;
    edid[d3 + 3] = 0xfd;
    edid[d3 + 5] = 30;
    edid[d3 + 6] = 144;
    edid[d3 + 7] = 15;
    edid[d3 + 8] = 255;
    edid[d3 + 9] = 60;
    edid[d3 + 10] = 0x01;

    edid[108 + 3] = 0x10;

    let sum: u8 = edid[..127].iter().fold(0u8, |acc, &b| acc.wrapping_add(b));
    edid[127] = 0u8.wrapping_sub(sum);
    edid
}

fn transfer_to_host_2d(
    res: &mut GpuResource2D,
    rx: u32,
    ry: u32,
    rw: u32,
    rh: u32,
    offset: u64,
    mem: &DmaMemory,
) {
    if res.backing.is_empty() || rw == 0 || rh == 0 {
        return;
    }
    let stride = (res.width as usize) * 4;
    let copy_w = rw.min(res.width.saturating_sub(rx)) as usize;
    let copy_h = rh.min(res.height.saturating_sub(ry)) as usize;
    let row_bytes = copy_w * 4;
    let mut row_buf = vec![0u8; row_bytes];

    for row in 0..copy_h {
        let dst_y = (ry as usize) + row;
        let src_off = (offset as usize) + row * stride;
        read_scatter_gather(&res.backing, src_off, &mut row_buf, mem);
        let dst_off = dst_y * stride + (rx as usize) * 4;
        if dst_off + row_bytes > res.pixels.len() {
            break;
        }
        convert_row_to_rgba(
            res.format,
            &row_buf,
            &mut res.pixels[dst_off..dst_off + row_bytes],
        );
    }
}

fn read_scatter_gather(
    backing: &[BackingEntry],
    mut src_off: usize,
    dst: &mut [u8],
    mem: &DmaMemory,
) {
    let mut dst_pos = 0;
    for entry in backing {
        let elen = entry.length as usize;
        if src_off >= elen {
            src_off -= elen;
            continue;
        }
        let avail = elen - src_off;
        let take = avail.min(dst.len() - dst_pos);
        let _ = mem.read_slice(
            entry.addr + src_off as u64,
            &mut dst[dst_pos..dst_pos + take],
        );
        dst_pos += take;
        src_off = 0;
        if dst_pos >= dst.len() {
            break;
        }
    }
}

fn convert_row_to_rgba(format: u32, src: &[u8], dst: &mut [u8]) {
    let (src_px, _) = src.as_chunks::<4>();
    let (dst_px, _) = dst.as_chunks_mut::<4>();
    match format {
        FORMAT_R8G8B8A8_UNORM => dst.copy_from_slice(src),
        FORMAT_R8G8B8X8_UNORM => {
            for (s, d) in src_px.iter().zip(dst_px.iter_mut()) {
                *d = [s[0], s[1], s[2], 0xff];
            }
        }
        FORMAT_B8G8R8A8_UNORM => {
            for (s, d) in src_px.iter().zip(dst_px.iter_mut()) {
                *d = [s[2], s[1], s[0], s[3]];
            }
        }
        FORMAT_B8G8R8X8_UNORM => {
            for (s, d) in src_px.iter().zip(dst_px.iter_mut()) {
                *d = [s[2], s[1], s[0], 0xff];
            }
        }
        FORMAT_A8R8G8B8_UNORM | FORMAT_X8R8G8B8_UNORM => {
            let opaque = format == FORMAT_X8R8G8B8_UNORM;
            for (s, d) in src_px.iter().zip(dst_px.iter_mut()) {
                *d = [s[1], s[2], s[3], if opaque { 0xff } else { s[0] }];
            }
        }
        _ => dst.copy_from_slice(src),
    }
}

fn make_hdr(resp_type: u32, flags: u32) -> Vec<u8> {
    let mut out = vec![0u8; CTRL_HDR_SIZE];
    out[0..4].copy_from_slice(&resp_type.to_le_bytes());
    out[4..8].copy_from_slice(&flags.to_le_bytes());
    out
}

fn read_u32_le(buf: &[u8], off: usize) -> u32 {
    u32::from_le_bytes([buf[off], buf[off + 1], buf[off + 2], buf[off + 3]])
}

fn read_u64_le(buf: &[u8], off: usize) -> u64 {
    u64::from_le_bytes([
        buf[off],
        buf[off + 1],
        buf[off + 2],
        buf[off + 3],
        buf[off + 4],
        buf[off + 5],
        buf[off + 6],
        buf[off + 7],
    ])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn edid_1_4_has_valid_header_checksum_and_resolution() {
        let edid = generate_edid_1_4(1920, 1080);
        assert_eq!(
            &edid[0..8],
            &[0x00, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0x00]
        );
        let sum: u8 = edid.iter().fold(0u8, |a, &b| a.wrapping_add(b));
        assert_eq!(sum, 0);
        let h_active = u32::from(edid[56]) | ((u32::from(edid[58] >> 4)) << 8);
        let v_active = u32::from(edid[59]) | ((u32::from(edid[61] >> 4)) << 8);
        assert_eq!((h_active, v_active), (1920, 1080));
    }

    #[test]
    fn translate_guest_iovecs_rejects_oversized_counts_and_tseg() {
        use crate::memory::GuestMemory;

        let mem = Arc::new(GuestMemory::new(4 * 1024 * 1024).unwrap());
        mem.set_protected_tseg_size(1024 * 1024); // [0x30_0000, 0x40_0000)
        let dma = mem.dma_view();

        // Huge nr_entries with tiny slice must be rejected without allocating.
        assert!(VirtioGpu::translate_guest_iovecs(&[0u8; 16], 1_000_000, &dma).is_none());

        // Entry pointing into protected TSEG must be rejected.
        let mut tseg_entry = [0u8; 16];
        tseg_entry[0..8].copy_from_slice(&0x30_0000u64.to_le_bytes());
        tseg_entry[8..12].copy_from_slice(&4096u32.to_le_bytes());
        assert!(VirtioGpu::translate_guest_iovecs(&tseg_entry, 1, &dma).is_none());

        // Valid entry in normal RAM succeeds.
        let mut ok_entry = [0u8; 16];
        ok_entry[0..8].copy_from_slice(&0x10_0000u64.to_le_bytes());
        ok_entry[8..12].copy_from_slice(&4096u32.to_le_bytes());
        let iovs = VirtioGpu::translate_guest_iovecs(&ok_entry, 1, &dma).unwrap();
        assert_eq!(iovs.0.len(), 1);
        assert_eq!(iovs.0[0].iov_len, 4096);
    }
}

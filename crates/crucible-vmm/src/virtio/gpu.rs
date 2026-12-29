//! Modern VirtIO 1.2 GPU 2D + 3D device (`virtio-gpu`, device ID 16) with:
//! - `VIRTIO_GPU_F_VIRGL` + `VIRTIO_GPU_F_RESOURCE_BLOB` + `VIRTIO_GPU_F_CONTEXT_INIT`
//!   (Virgl2 OpenGL + Vulkan Venus via dynamically loaded `libvirglrenderer.so.1`)
//! - Dynamic 64-bit PCIe BAR2 `RESOURCE_BLOB` KVM memory slot mapping via `KvmSlotLease`
//! - Explicit guest↔backend fence ID mapping and asynchronous fence retirement
//! - `VIRTIO_GPU_F_EDID` dynamic guest display resize (EDID 1.4 DTD + config IRQ)
//! - Hardware cursor plane (`UPDATE_CURSOR` / `MOVE_CURSOR`, 2D & 3D)
//! - Versioned multi-plane `DMA-BUF` (3D) and shared-`memfd` (2D) scanout delivery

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

use crate::cua::{DamageRect, FrameSurface, ReadbackResult};
use crate::error::Result;
use crate::kvm::{KvmSlotLease, KvmSlotManager};
use crate::memory::DmaMemory;
use crate::virtio::virgl::{
    DmaBufPlane, VirglBox, VirglRenderer, VirglResourceCreateArgs, VirglResourceCreateBlobArgs,
};
use crate::virtio::{
    HostEventWake, QueueLimits, VIRTIO_DEVICE_GPU, VIRTIO_F_VERSION_1, ValidatedDesc, VirtQueue,
    VirtioDevice, write_to_descs,
};

// VirtIO GPU feature & header flags
const VIRTIO_GPU_F_VIRGL: u64 = 1 << 0;
const VIRTIO_GPU_F_EDID: u64 = 1 << 1;
const VIRTIO_GPU_F_RESOURCE_BLOB: u64 = 1 << 3;
const VIRTIO_GPU_F_CONTEXT_INIT: u64 = 1 << 4;
const VIRTIO_GPU_FLAG_FENCE: u32 = 1 << 0;
const VIRTIO_GPU_FLAG_INFO_RING_IDX: u32 = 1 << 1;
const VIRTIO_GPU_EVENT_DISPLAY: u32 = 1 << 0;

// VirtIO GPU commands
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

// Pixel formats & DRM FourCCs
const FORMAT_B8G8R8A8_UNORM: u32 = 1;
const FORMAT_B8G8R8X8_UNORM: u32 = 2;
const FORMAT_A8R8G8B8_UNORM: u32 = 3;
const FORMAT_X8R8G8B8_UNORM: u32 = 4;
const FORMAT_R8G8B8A8_UNORM: u32 = 67;
const FORMAT_R8G8B8X8_UNORM: u32 = 134;
const DRM_FORMAT_ARGB8888: u32 = u32::from_le_bytes(*b"AR24");
const DRM_FORMAT_XRGB8888: u32 = u32::from_le_bytes(*b"XR24");
const DRM_FORMAT_ABGR8888: u32 = u32::from_le_bytes(*b"AB24");
const DRM_FORMAT_XBGR8888: u32 = u32::from_le_bytes(*b"XB24");

const CTRL_HDR_SIZE: usize = 24;
const MAX_TOTAL_GPU_RESOURCE_BYTES: usize = 512 * 1024 * 1024;

/// Default 64-bit PCIe Shared Memory BAR2 size for host-visible `RESOURCE_BLOB` mappings (4 GiB).
pub const GPU_SHM_BAR_SIZE: u64 = 4 * 1024 * 1024 * 1024;

/// Versioned multi-plane DMA-BUF scanout descriptor.
#[derive(Debug)]
pub struct ScanoutDmaBuf {
    pub generation: u64,
    pub width: u32,
    pub height: u32,
    pub crop: Option<[u32; 4]>,
    pub fourcc: u32,
    pub modifier: u64,
    pub y0_top: bool,
    pub planes: Vec<DmaBufPlane>,
}

/// Events emitted by [`VirtioGpu`] to Crucible's native `display.sock` server.
#[derive(Debug)]
pub enum GpuDisplayEvent {
    ScanoutMemfd {
        generation: u64,
        fd: OwnedFd,
        width: u32,
        height: u32,
        stride: u32,
    },
    ScanoutDmaBuf(ScanoutDmaBuf),
    Damage(DamageRect),
    CursorDefine {
        width: u32,
        height: u32,
        hot_x: i32,
        hot_y: i32,
        rgba: Vec<u8>,
    },
    CursorMove {
        x: i32,
        y: i32,
        visible: bool,
    },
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
    pixels: Vec<u8>,
    backing: Vec<BackingEntry>,
}

/// Heap-pinned `libc::iovec` slice pointing into `GuestMemoryMmap` (valid for VM lifetime).
struct SendIovecs(Box<[libc::iovec]>);
// SAFETY: Every `iov_base` points into `GuestMemoryMmap` backed by the VM's `memfd`.
unsafe impl Send for SendIovecs {}

struct GpuResource3D {
    width: u32,
    height: u32,
    fourcc: u32,
    stride: u32,
    offset: u32,
    _iovecs: Option<SendIovecs>,
    mapped_blob: Option<KvmSlotLease>,
}

struct PendingFence {
    head: u16,
    resp_descs: Vec<ValidatedDesc>,
    resp_bytes: Vec<u8>,
    ctx_id: u32,
    ring_idx: u32,
    backend_fence_id: u64,
    per_context: bool,
}

/// Thread-safe handle allowing the display server to request dynamic guest resizes.
#[derive(Clone)]
pub struct VirtioGpuHandle {
    pending_resize: Arc<Mutex<Option<(u32, u32)>>>,
    wake_fd: Arc<EventFd>,
}

impl VirtioGpuHandle {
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

/// Shared active 3D scanout state `(res_id, width, height, fourcc, crop, generation)`.
type Active3dScanout = Arc<Mutex<Option<(u32, u32, u32, u32, Option<[u32; 4]>, u64)>>>;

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
    scanout_generation: u64,
    active_3d_scanout: Active3dScanout,
    scanout_memfd: Option<ScanoutMemfd>,
    cursor_visible: bool,
    surface: Arc<FrameSurface>,
    event_sink: Option<GpuEventSink>,
    pending_resize: Arc<Mutex<Option<(u32, u32)>>>,
    wake_fd: Arc<EventFd>,
    gpu_3d: Option<Gpu3dConfig>,
    pending_fences: Vec<PendingFence>,
    next_backend_fence: u64,
    next_legacy_fence: u32,
    trace_gpu: bool,
}

impl Drop for VirtioGpu {
    fn drop(&mut self) {
        if self.unmap_all_blobs().is_ok() {
            self.virgl = None;
        }
    }
}

impl VirtioGpu {
    pub fn new(width: u32, height: u32, surface: Arc<FrameSurface>) -> Self {
        Self::new_with_handle(width, height, surface, None).0
    }

    pub fn new_with_handle(
        width: u32,
        height: u32,
        surface: Arc<FrameSurface>,
        event_sink: Option<GpuEventSink>,
    ) -> (Self, VirtioGpuHandle) {
        Self::new_with_options(width, height, surface, event_sink, None)
    }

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
        let virgl = gpu_3d.as_ref().and_then(|cfg| {
            VirglRenderer::try_init_with_options(Arc::clone(&wake_fd), cfg.allow_venus)
        });
        let active_3d_scanout: Active3dScanout = Arc::new(Mutex::new(None));
        if let Some(v) = &virgl {
            let rb = v.readback_handle();
            let active_ref = Arc::clone(&active_3d_scanout);
            surface.set_readback(Some(Arc::new(move || {
                let Some((res_id, w, h, fourcc, crop, generation)) =
                    *active_ref.lock().unwrap_or_else(|e| e.into_inner())
                else {
                    return ReadbackResult::No3dActive;
                };
                match rb.read_scanout_rgba(res_id, w, h, fourcc, crop) {
                    Some((width, height, rgba)) => ReadbackResult::Ok {
                        width,
                        height,
                        generation,
                        rgba,
                    },
                    None => ReadbackResult::Failed(format!(
                        "renderer readback unavailable for 3D resource {res_id}"
                    )),
                }
            })));
        }
        let gpu = Self {
            width,
            height,
            events_read: 0,
            virgl,
            resources_2d: HashMap::new(),
            resources_3d: HashMap::new(),
            total_resource_bytes: 0,
            scanout_resource_id: 0,
            scanout_rect: None,
            scanout_dmabuf_exported_id: None,
            scanout_generation: 0,
            active_3d_scanout,
            scanout_memfd: None,
            cursor_visible: false,
            surface,
            event_sink,
            pending_resize,
            wake_fd,
            gpu_3d,
            pending_fences: Vec::new(),
            next_backend_fence: 1,
            next_legacy_fence: 1,
            trace_gpu: std::env::var_os("CRUCIBLE_TRACE_GPU").is_some(),
        };
        (gpu, handle)
    }

    pub fn has_3d(&self) -> bool {
        self.virgl.is_some()
    }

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

    fn next_scanout_gen(&mut self) -> u64 {
        self.scanout_generation = self.scanout_generation.wrapping_add(1).max(1);
        self.scanout_generation
    }

    fn clear_active_scanout(&mut self) {
        self.scanout_resource_id = 0;
        self.scanout_rect = None;
        self.scanout_dmabuf_exported_id = None;
        *self
            .active_3d_scanout
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = None;
        let _ = self.next_scanout_gen();
        self.emit(GpuDisplayEvent::Disabled);
    }

    fn unmap_blob_resource(&mut self, res_id: u32) -> Result<()> {
        if let Some(res) = self.resources_3d.get_mut(&res_id)
            && let Some(lease) = res.mapped_blob.take()
        {
            if let Some(cfg) = &self.gpu_3d
                && let Err(err) = cfg.kvm_slots.unmap_lease(lease)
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
        first_err.map_or(Ok(()), Err)
    }

    fn visible_scanout_rect(&self, alloc_w: u32, alloc_h: u32) -> (u32, u32, u32, u32) {
        match self.scanout_rect {
            Some(sr) => {
                let x = sr.x.min(alloc_w);
                let y = sr.y.min(alloc_h);
                let w = sr.width.min(alloc_w.saturating_sub(x));
                let h = sr.height.min(alloc_h.saturating_sub(y));
                if w > 0 && h > 0 {
                    (x, y, w, h)
                } else {
                    (0, 0, alloc_w, alloc_h)
                }
            }
            None => (0, 0, alloc_w, alloc_h),
        }
    }

    fn export_and_emit_dmabuf(&mut self, res_id: u32) -> bool {
        let (Some(virgl), Some(res)) = (&self.virgl, self.resources_3d.get(&res_id)) else {
            return false;
        };
        let fw = if res.width > 0 { res.width } else { self.width };
        let fh = if res.height > 0 {
            res.height
        } else {
            self.height
        };
        let fourcc = if res.fourcc != 0 {
            res.fourcc
        } else {
            DRM_FORMAT_XRGB8888
        };
        let stride = if res.stride > 0 {
            res.stride
        } else {
            fw.saturating_mul(4)
        };
        let Some(dma) = virgl.export_dmabuf(res_id, fw, fh, fourcc, stride, res.offset) else {
            return false;
        };
        let (cx, cy, cw, ch) = self.visible_scanout_rect(dma.width, dma.height);
        let crop =
            (cx != 0 || cy != 0 || cw != dma.width || ch != dma.height).then_some([cx, cy, cw, ch]);
        self.scanout_memfd = None;
        self.scanout_dmabuf_exported_id = Some(res_id);
        let generation = self.next_scanout_gen();
        *self
            .active_3d_scanout
            .lock()
            .unwrap_or_else(|e| e.into_inner()) =
            Some((res_id, dma.width, dma.height, dma.fourcc, crop, generation));
        self.emit(GpuDisplayEvent::ScanoutDmaBuf(ScanoutDmaBuf {
            generation,
            width: dma.width,
            height: dma.height,
            crop,
            fourcc: dma.fourcc,
            modifier: dma.modifier,
            y0_top: dma.y0_top,
            planes: dma.planes,
        }));
        true
    }

    #[allow(
        clippy::too_many_arguments,
        reason = "scanout crop + dirty-rect memfd sync parameters"
    )]
    fn sync_scanout_memfd(
        &mut self,
        scanout_w: u32,
        scanout_h: u32,
        src_pixels: &[u8],
        src_stride_px: u32,
        src_origin_x: u32,
        src_origin_y: u32,
        rect: DamageRect,
    ) {
        self.scanout_dmabuf_exported_id = None;
        let needs_new = self
            .scanout_memfd
            .as_ref()
            .is_none_or(|m| m.width != scanout_w || m.height != scanout_h);
        if needs_new {
            if let Some(memfd) = ScanoutMemfd::new(scanout_w, scanout_h) {
                let dst_stride = (scanout_w as usize) * 4;
                let src_stride = (src_stride_px as usize) * 4;
                if src_origin_x == 0 && src_origin_y == 0 && src_stride == dst_stride {
                    memfd.write_at(0, &src_pixels[..memfd.len.min(src_pixels.len())]);
                } else {
                    for row in 0..(scanout_h as usize) {
                        let s = ((src_origin_y as usize) + row) * src_stride
                            + (src_origin_x as usize) * 4;
                        if s + dst_stride <= src_pixels.len() {
                            memfd.write_at(row * dst_stride, &src_pixels[s..s + dst_stride]);
                        }
                    }
                }
                let dup = memfd.duplicate_fd();
                self.scanout_memfd = Some(memfd);
                if let Some(fd) = dup {
                    let generation = self.next_scanout_gen();
                    self.emit(GpuDisplayEvent::ScanoutMemfd {
                        generation,
                        fd,
                        width: scanout_w,
                        height: scanout_h,
                        stride: scanout_w.saturating_mul(4),
                    });
                }
            }
            return;
        }
        if let Some(memfd) = self.scanout_memfd.as_ref() {
            let dst_stride = (scanout_w as usize) * 4;
            let src_stride = (src_stride_px as usize) * 4;
            let copy_h = rect.height.min(scanout_h.saturating_sub(rect.y)) as usize;
            let row_bytes = (rect.width.min(scanout_w.saturating_sub(rect.x)) as usize) * 4;
            for row in 0..copy_h {
                let dy = (rect.y as usize) + row;
                let s = ((src_origin_y as usize) + dy) * src_stride
                    + ((src_origin_x + rect.x) as usize) * 4;
                let d = dy * dst_stride + (rect.x as usize) * 4;
                if d + row_bytes <= memfd.len && s + row_bytes <= src_pixels.len() {
                    memfd.write_at(d, &src_pixels[s..s + row_bytes]);
                }
            }
            self.emit(GpuDisplayEvent::Damage(rect));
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
        let body = &req[CTRL_HDR_SIZE..];
        let mut is_3d_cmd = false;

        let mut resp = match cmd_type {
            CMD_GET_DISPLAY_INFO => {
                let mut out = vec![0u8; CTRL_HDR_SIZE + 16 * 24];
                out[0..4].copy_from_slice(&RESP_OK_DISPLAY_INFO.to_le_bytes());
                out[CTRL_HDR_SIZE + 8..CTRL_HDR_SIZE + 12]
                    .copy_from_slice(&self.width.to_le_bytes());
                out[CTRL_HDR_SIZE + 12..CTRL_HDR_SIZE + 16]
                    .copy_from_slice(&self.height.to_le_bytes());
                out[CTRL_HDR_SIZE + 16..CTRL_HDR_SIZE + 20].copy_from_slice(&1u32.to_le_bytes());
                out
            }
            CMD_GET_EDID if body.len() >= 8 => {
                if read_u32_le(body, 0) != 0 {
                    make_hdr(RESP_ERR_INVALID_PARAMETER, 0)
                } else {
                    let mut out = vec![0u8; CTRL_HDR_SIZE + 8 + 1024];
                    out[0..4].copy_from_slice(&RESP_OK_EDID.to_le_bytes());
                    out[CTRL_HDR_SIZE..CTRL_HDR_SIZE + 4].copy_from_slice(&128u32.to_le_bytes());
                    out[CTRL_HDR_SIZE + 8..CTRL_HDR_SIZE + 136]
                        .copy_from_slice(&generate_edid_1_4(self.width, self.height));
                    out
                }
            }
            CMD_GET_CAPSET_INFO if body.len() >= 4 => {
                let idx = read_u32_le(body, 0) as usize;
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
            CMD_GET_CAPSET if body.len() >= 8 => {
                let (cap_id, cap_ver) = (read_u32_le(body, 0), read_u32_le(body, 4));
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
            CMD_RESOURCE_CREATE_2D if body.len() >= 16 => self.cmd_create_2d(body),
            CMD_RESOURCE_CREATE_3D if body.len() >= 44 => {
                is_3d_cmd = true;
                self.cmd_create_3d(body)
            }
            CMD_RESOURCE_CREATE_BLOB if body.len() >= 32 => {
                is_3d_cmd = true;
                self.cmd_create_blob(ctx_id, body, mem)
            }
            CMD_RESOURCE_UNREF if body.len() >= 4 => {
                let res_id = read_u32_le(body, 0);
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
                    self.clear_active_scanout();
                }
                make_hdr(RESP_OK_NODATA, 0)
            }
            CMD_SET_SCANOUT if body.len() >= 24 => {
                let rect = read_rect(body, 0);
                let (scanout_id, res_id) = (read_u32_le(body, 16), read_u32_le(body, 20));
                if scanout_id == 0 {
                    if res_id == 0 {
                        self.clear_active_scanout();
                    } else {
                        self.scanout_resource_id = res_id;
                        self.scanout_rect = (rect.width > 0 && rect.height > 0).then_some(rect);
                        if self.resources_3d.contains_key(&res_id) {
                            is_3d_cmd = true;
                            let _ = self.export_and_emit_dmabuf(res_id);
                        }
                    }
                }
                make_hdr(RESP_OK_NODATA, 0)
            }
            CMD_SET_SCANOUT_BLOB if body.len() >= 72 => {
                is_3d_cmd = true;
                let rect = read_rect(body, 0);
                let (scanout_id, res_id) = (read_u32_le(body, 16), read_u32_le(body, 20));
                let (width, height, format) = (
                    read_u32_le(body, 24),
                    read_u32_le(body, 28),
                    read_u32_le(body, 32),
                );
                let (stride0, offset0) = (read_u32_le(body, 40), read_u32_le(body, 56));
                if scanout_id == 0 {
                    if res_id == 0 {
                        self.clear_active_scanout();
                    } else if let Some(res) = self.resources_3d.get_mut(&res_id) {
                        self.scanout_resource_id = res_id;
                        self.scanout_rect = (rect.width > 0 && rect.height > 0).then_some(rect);
                        res.width = width;
                        res.height = height;
                        res.fourcc = virtio_format_to_fourcc(format);
                        res.stride = stride0;
                        res.offset = offset0;
                        let (_, _, sw, sh) = self.visible_scanout_rect(width, height);
                        self.surface.record_damage(
                            sw,
                            sh,
                            vec![DamageRect {
                                x: 0,
                                y: 0,
                                width: sw,
                                height: sh,
                            }],
                        );
                        let _ = self.export_and_emit_dmabuf(res_id);
                    }
                }
                make_hdr(RESP_OK_NODATA, 0)
            }
            CMD_RESOURCE_ATTACH_BACKING if body.len() >= 8 => {
                let (res_id, nr_entries) = (read_u32_le(body, 0), read_u32_le(body, 4) as usize);
                let entries = &body[8..];
                if let Some(res) = self.resources_2d.get_mut(&res_id) {
                    res.backing.clear();
                    for i in 0..nr_entries.min(entries.len() / 16) {
                        let off = i * 16;
                        res.backing.push(BackingEntry {
                            addr: read_u64_le(entries, off),
                            length: read_u32_le(entries, off + 8),
                        });
                    }
                    make_hdr(RESP_OK_NODATA, 0)
                } else if self.resources_3d.contains_key(&res_id) {
                    is_3d_cmd = true;
                    if let (Some(virgl), Some(mut iovs)) = (
                        &self.virgl,
                        Self::translate_guest_iovecs(entries, nr_entries, mem),
                    ) {
                        // SAFETY: `iovs` stays in `GpuResource3D` until detach/unref.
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
            CMD_RESOURCE_DETACH_BACKING if body.len() >= 4 => {
                let res_id = read_u32_le(body, 0);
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
            CMD_TRANSFER_TO_HOST_2D if body.len() >= 28 => {
                let r = read_rect(body, 0);
                let (offset, res_id) = (read_u64_le(body, 16), read_u32_le(body, 24));
                if let Some(res) = self.resources_2d.get_mut(&res_id) {
                    transfer_to_host_2d(res, r.x, r.y, r.width, r.height, offset, mem);
                    make_hdr(RESP_OK_NODATA, 0)
                } else if self.resources_3d.contains_key(&res_id) {
                    is_3d_cmd = true;
                    if let Some(virgl) = &self.virgl {
                        let b = VirglBox {
                            x: r.x,
                            y: r.y,
                            z: 0,
                            w: r.width,
                            h: r.height,
                            d: 1,
                        };
                        let _ = virgl.transfer_to_host_3d(res_id, ctx_id, 0, 0, 0, b, offset);
                        make_hdr(RESP_OK_NODATA, 0)
                    } else {
                        make_hdr(RESP_ERR_UNSPEC, 0)
                    }
                } else {
                    make_hdr(RESP_ERR_INVALID_RESOURCE_ID, 0)
                }
            }
            CMD_TRANSFER_TO_HOST_3D | CMD_TRANSFER_FROM_HOST_3D if body.len() >= 48 => {
                is_3d_cmd = true;
                let box_ = read_virgl_box(body, 0);
                let (offset, res_id, level, stride, layer_stride) = (
                    read_u64_le(body, 24),
                    read_u32_le(body, 32),
                    read_u32_le(body, 36),
                    read_u32_le(body, 40),
                    read_u32_le(body, 44),
                );
                if let Some(virgl) = &self.virgl {
                    let res = if cmd_type == CMD_TRANSFER_TO_HOST_3D {
                        virgl.transfer_to_host_3d(
                            res_id,
                            ctx_id,
                            level,
                            stride,
                            layer_stride,
                            box_,
                            offset,
                        )
                    } else {
                        virgl.transfer_from_host_3d(
                            res_id,
                            ctx_id,
                            level,
                            stride,
                            layer_stride,
                            box_,
                            offset,
                        )
                    };
                    make_hdr(
                        if res.is_ok() {
                            RESP_OK_NODATA
                        } else {
                            RESP_ERR_INVALID_PARAMETER
                        },
                        0,
                    )
                } else {
                    make_hdr(RESP_ERR_UNSPEC, 0)
                }
            }
            CMD_SUBMIT_3D if body.len() >= 8 => {
                is_3d_cmd = true;
                let size = read_u32_le(body, 0) as usize;
                if let Some(virgl) = &self.virgl
                    && 8 + size <= body.len()
                    && virgl.submit_cmd(ctx_id, &body[8..8 + size]).is_ok()
                {
                    make_hdr(RESP_OK_NODATA, 0)
                } else {
                    make_hdr(RESP_ERR_INVALID_PARAMETER, 0)
                }
            }
            CMD_CTX_CREATE if body.len() >= 8 => {
                is_3d_cmd = true;
                let nlen = (read_u32_le(body, 0) as usize).min(64);
                let context_init = read_u32_le(body, 4);
                let name = &body[8..(8 + nlen).min(body.len())];
                match &self.virgl {
                    Some(v) if v.context_create(ctx_id, context_init, name).is_ok() => {
                        make_hdr(RESP_OK_NODATA, 0)
                    }
                    Some(_) => make_hdr(RESP_ERR_INVALID_CONTEXT_ID, 0),
                    None => make_hdr(RESP_ERR_UNSPEC, 0),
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
            CMD_CTX_ATTACH_RESOURCE | CMD_CTX_DETACH_RESOURCE if body.len() >= 4 => {
                is_3d_cmd = true;
                let res_id = read_u32_le(body, 0);
                if let Some(virgl) = &self.virgl {
                    if cmd_type == CMD_CTX_ATTACH_RESOURCE {
                        virgl.ctx_attach_resource(ctx_id, res_id);
                    } else {
                        virgl.ctx_detach_resource(ctx_id, res_id);
                    }
                    make_hdr(RESP_OK_NODATA, 0)
                } else {
                    make_hdr(RESP_ERR_UNSPEC, 0)
                }
            }
            CMD_RESOURCE_MAP_BLOB if body.len() >= 16 => {
                is_3d_cmd = true;
                self.handle_map_blob(read_u32_le(body, 0), read_u64_le(body, 8))
            }
            CMD_RESOURCE_UNMAP_BLOB if body.len() >= 4 => {
                is_3d_cmd = true;
                let res_id = read_u32_le(body, 0);
                if !self.resources_3d.contains_key(&res_id) {
                    make_hdr(RESP_ERR_INVALID_RESOURCE_ID, 0)
                } else if self.unmap_blob_resource(res_id).is_ok() {
                    make_hdr(RESP_OK_NODATA, 0)
                } else {
                    make_hdr(RESP_ERR_UNSPEC, 0)
                }
            }
            CMD_RESOURCE_FLUSH if body.len() >= 20 => {
                let (resp, was_3d) = self.cmd_flush(read_rect(body, 0), read_u32_le(body, 16));
                is_3d_cmd = was_3d;
                resp
            }
            CMD_UPDATE_CURSOR if body.len() >= 32 => self.cmd_update_cursor(body),
            CMD_MOVE_CURSOR if body.len() >= 16 => {
                self.emit(GpuDisplayEvent::CursorMove {
                    x: read_u32_le(body, 4) as i32,
                    y: read_u32_le(body, 8) as i32,
                    visible: self.cursor_visible,
                });
                make_hdr(RESP_OK_NODATA, 0)
            }
            _ => make_hdr(RESP_ERR_UNSPEC, 0),
        };

        let fenced = (flags & VIRTIO_GPU_FLAG_FENCE) != 0;
        if fenced && resp.len() >= CTRL_HDR_SIZE {
            resp[4..8].copy_from_slice(
                &(flags & (VIRTIO_GPU_FLAG_FENCE | VIRTIO_GPU_FLAG_INFO_RING_IDX)).to_le_bytes(),
            );
            resp[8..16].copy_from_slice(&fence_id.to_le_bytes());
            resp[16..20].copy_from_slice(&ctx_id.to_le_bytes());
            resp[20] = ring_idx as u8;
        }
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

    fn cmd_create_2d(&mut self, body: &[u8]) -> Vec<u8> {
        let (res_id, format, width, height) = (
            read_u32_le(body, 0),
            read_u32_le(body, 4),
            read_u32_le(body, 8),
            read_u32_le(body, 12),
        );
        if res_id == 0 || width == 0 || height == 0 || width > 8192 || height > 8192 {
            return make_hdr(RESP_ERR_INVALID_PARAMETER, 0);
        }
        let Some(byte_len) = (width as usize)
            .checked_mul(height as usize)
            .and_then(|n| n.checked_mul(4))
        else {
            return make_hdr(RESP_ERR_INVALID_PARAMETER, 0);
        };
        let prev_len = self.resources_2d.get(&res_id).map_or(0, |r| r.pixels.len());
        let next_total = self
            .total_resource_bytes
            .saturating_sub(prev_len)
            .saturating_add(byte_len);
        if next_total > MAX_TOTAL_GPU_RESOURCE_BYTES {
            return make_hdr(RESP_ERR_UNSPEC, 0);
        }
        let mut pixels = Vec::new();
        if pixels.try_reserve_exact(byte_len).is_err() {
            return make_hdr(RESP_ERR_UNSPEC, 0);
        }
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

    fn cmd_create_3d(&mut self, body: &[u8]) -> Vec<u8> {
        let Some(virgl) = &self.virgl else {
            return make_hdr(RESP_ERR_UNSPEC, 0);
        };
        let args = VirglResourceCreateArgs {
            handle: read_u32_le(body, 0),
            target: read_u32_le(body, 4),
            format: read_u32_le(body, 8),
            bind: read_u32_le(body, 12),
            width: read_u32_le(body, 16),
            height: read_u32_le(body, 20),
            depth: read_u32_le(body, 24),
            array_size: read_u32_le(body, 28),
            last_level: read_u32_le(body, 32),
            nr_samples: read_u32_le(body, 36),
            flags: read_u32_le(body, 40),
        };
        if virgl.resource_create_3d(args).is_ok() {
            self.resources_3d.insert(
                args.handle,
                GpuResource3D {
                    width: args.width,
                    height: args.height,
                    fourcc: virtio_format_to_fourcc(args.format),
                    stride: args.width.saturating_mul(4),
                    offset: 0,
                    _iovecs: None,
                    mapped_blob: None,
                },
            );
            make_hdr(RESP_OK_NODATA, 0)
        } else {
            make_hdr(RESP_ERR_INVALID_PARAMETER, 0)
        }
    }

    fn cmd_create_blob(&mut self, ctx_id: u32, body: &[u8], mem: &DmaMemory) -> Vec<u8> {
        let Some(virgl) = &self.virgl else {
            return make_hdr(RESP_ERR_UNSPEC, 0);
        };
        let (res_id, blob_mem, blob_flags, nr_entries) = (
            read_u32_le(body, 0),
            read_u32_le(body, 4),
            read_u32_le(body, 8),
            read_u32_le(body, 12) as usize,
        );
        let (blob_id, size) = (read_u64_le(body, 16), read_u64_le(body, 24));
        let iovecs = if nr_entries > 0 {
            let Some(v) = Self::translate_guest_iovecs(&body[32..], nr_entries, mem) else {
                return make_hdr(RESP_ERR_INVALID_PARAMETER, 0);
            };
            Some(v)
        } else {
            None
        };
        let (iov_ptr, num_iovs) = iovecs
            .as_ref()
            .map_or((std::ptr::null(), 0), |v| (v.0.as_ptr(), v.0.len() as u32));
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
    }

    fn cmd_flush(&mut self, r: DamageRect, res_id: u32) -> (Vec<u8>, bool) {
        if let Some(res) = self.resources_2d.get(&res_id) {
            if res_id == self.scanout_resource_id {
                *self
                    .active_3d_scanout
                    .lock()
                    .unwrap_or_else(|e| e.into_inner()) = None;
                let (sx, sy, sw, sh) = self.visible_scanout_rect(res.width, res.height);
                if let Some(rect) = clip_damage(r, sx, sy, sw, sh) {
                    let (rw, pixels) = (res.width, res.pixels.clone());
                    self.surface
                        .publish_scanout_damage(sw, sh, &pixels, rw, sx, sy, rect);
                    self.sync_scanout_memfd(sw, sh, &pixels, rw, sx, sy, rect);
                }
            }
            return (make_hdr(RESP_OK_NODATA, 0), false);
        }
        if let Some(res) = self.resources_3d.get(&res_id) {
            if res_id == self.scanout_resource_id {
                let aw = if res.width > 0 { res.width } else { self.width };
                let ah = if res.height > 0 {
                    res.height
                } else {
                    self.height
                };
                let (sx, sy, sw, sh) = self.visible_scanout_rect(aw, ah);
                let rect = clip_damage(r, sx, sy, sw, sh).unwrap_or(DamageRect {
                    x: 0,
                    y: 0,
                    width: sw,
                    height: sh,
                });
                self.surface.record_damage(sw, sh, vec![rect]);
                if self.scanout_dmabuf_exported_id != Some(res_id) {
                    let _ = self.export_and_emit_dmabuf(res_id);
                }
                self.emit(GpuDisplayEvent::Damage(rect));
            }
            return (make_hdr(RESP_OK_NODATA, 0), true);
        }
        (make_hdr(RESP_ERR_INVALID_RESOURCE_ID, 0), false)
    }

    fn cmd_update_cursor(&mut self, body: &[u8]) -> Vec<u8> {
        let (x, y) = (read_u32_le(body, 4) as i32, read_u32_le(body, 8) as i32);
        let res_id = read_u32_le(body, 16);
        let (hot_x, hot_y) = (read_u32_le(body, 20) as i32, read_u32_le(body, 24) as i32);
        if res_id == 0 {
            self.cursor_visible = false;
            self.emit(GpuDisplayEvent::CursorMove {
                x,
                y,
                visible: false,
            });
        } else if let Some((w, h, rgba)) = self
            .resources_2d
            .get(&res_id)
            .map(|r| (r.width, r.height, r.pixels.clone()))
            .or_else(|| self.virgl.as_ref().and_then(|v| v.get_cursor_rgba(res_id)))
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

    fn handle_map_blob(&mut self, res_id: u32, offset: u64) -> Vec<u8> {
        if !self.resources_3d.contains_key(&res_id) {
            return make_hdr(RESP_ERR_INVALID_RESOURCE_ID, 0);
        }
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
        let Some(gpa) = (aligned_size > 0
            && offset
                .checked_add(aligned_size)
                .is_some_and(|e| e <= cfg.shm_size))
        .then(|| shm_base.checked_add(offset))
        .flatten() else {
            let _ = virgl.resource_unmap(res_id);
            return make_hdr(RESP_ERR_INVALID_PARAMETER, 0);
        };
        // SAFETY: `host_ptr` stays mapped until `unmap_blob_resource` unmaps `lease` from KVM first.
        let Ok(lease) = (unsafe {
            cfg.kvm_slots
                .map_region(gpa, host_ptr as u64, aligned_size, false)
        }) else {
            let _ = virgl.resource_unmap(res_id);
            return make_hdr(RESP_ERR_UNSPEC, 0);
        };
        if let Some(res) = self.resources_3d.get_mut(&res_id) {
            res.mapped_blob = Some(lease);
        }
        let mut out = vec![0u8; CTRL_HDR_SIZE + 8];
        out[0..4].copy_from_slice(&RESP_OK_MAP_INFO.to_le_bytes());
        out[CTRL_HDR_SIZE..CTRL_HDR_SIZE + 4].copy_from_slice(&map_info.to_le_bytes());
        out
    }

    fn allocate_backend_fence(&mut self, per_context: bool) -> u64 {
        if per_context {
            let id = self.next_backend_fence;
            self.next_backend_fence = self.next_backend_fence.wrapping_add(1).max(1);
            id
        } else {
            let id = self.next_legacy_fence;
            self.next_legacy_fence = self.next_legacy_fence.wrapping_add(1).max(1);
            u64::from(id)
        }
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
                fence_is_retired(
                    pf.per_context,
                    pf.ctx_id,
                    pf.ring_idx,
                    pf.backend_fence_id,
                    *r,
                )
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

fn fence_is_retired(
    per_context: bool,
    ctx_id: u32,
    ring_idx: u32,
    backend_fence_id: u64,
    r: crate::virtio::virgl::RetiredFence,
) -> bool {
    if per_context != r.per_context {
        return false;
    }
    if per_context {
        r.ctx_id == ctx_id && r.ring_idx == ring_idx && backend_fence_id <= r.fence_id
    } else {
        (r.fence_id as u32).wrapping_sub(backend_fence_id as u32) < (u32::MAX / 2)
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

    fn snapshot_support(&self) -> crate::checkpoint::SnapshotSupport {
        if self.virgl.is_some() {
            crate::checkpoint::SnapshotSupport::Unsupported
        } else {
            crate::checkpoint::SnapshotSupport::Reconstructible
        }
    }

    fn config_read(&self, offset: u64, data: &mut [u8]) {
        let mut cfg = [0u8; 16];
        cfg[0..4].copy_from_slice(&self.events_read.to_le_bytes());
        cfg[8..12].copy_from_slice(&1u32.to_le_bytes());
        let num_capsets = self.virgl.as_ref().map_or(0, |v| v.capsets().len() as u32);
        cfg[12..16].copy_from_slice(&num_capsets.to_le_bytes());
        for (i, dst) in data.iter_mut().enumerate() {
            *dst = cfg.get(offset as usize + i).copied().unwrap_or(0);
        }
    }

    fn config_write(&mut self, offset: u64, data: &[u8]) {
        if offset == 4 && data.len() >= 4 {
            self.events_read &= !read_u32_le(data, 0);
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
        self.next_backend_fence = 1;
        self.next_legacy_fence = 1;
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
        let _ = self.wake_fd.read();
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
            let (head, resp_descs) = (chain.head, chain.writable);
            let (mut resp, defer_fence) = self.handle_ctrl(&req_buf, mem);

            if defer_fence && queue_idx == 0 && req_buf.len() >= CTRL_HDR_SIZE {
                let flags = read_u32_le(&req_buf, 4);
                let ctx_id = read_u32_le(&req_buf, 16);
                let ring_idx = ((flags & VIRTIO_GPU_FLAG_INFO_RING_IDX) != 0)
                    .then_some(u32::from(req_buf[20]));
                let per_context = ring_idx.is_some();
                let backend_fence_id = self.allocate_backend_fence(per_context);
                let created = self
                    .virgl
                    .as_ref()
                    .is_some_and(|v| v.create_fence(backend_fence_id, ctx_id, ring_idx).is_ok());
                if created {
                    self.pending_fences.push(PendingFence {
                        head,
                        resp_descs,
                        resp_bytes: resp,
                        ctx_id: if per_context { ctx_id } else { 0 },
                        ring_idx: ring_idx.unwrap_or(0),
                        backend_fence_id,
                        per_context,
                    });
                    continue;
                }
                // Never turn a failed fence creation into an immediate success.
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

fn clip_damage(r: DamageRect, sx: u32, sy: u32, sw: u32, sh: u32) -> Option<DamageRect> {
    let x0 = r.x.max(sx);
    let y0 = r.y.max(sy);
    let x1 = r.x.saturating_add(r.width).min(sx.saturating_add(sw));
    let y1 = r.y.saturating_add(r.height).min(sy.saturating_add(sh));
    (x1 > x0 && y1 > y0).then_some(DamageRect {
        x: x0 - sx,
        y: y0 - sy,
        width: x1 - x0,
        height: y1 - y0,
    })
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

fn read_rect(buf: &[u8], off: usize) -> DamageRect {
    DamageRect {
        x: read_u32_le(buf, off),
        y: read_u32_le(buf, off + 4),
        width: read_u32_le(buf, off + 8),
        height: read_u32_le(buf, off + 12),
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
    let (w, h) = (width.clamp(64, 4095), height.clamp(64, 4095));
    let mut edid = [0u8; 128];
    edid[0..8].copy_from_slice(&[0x00, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0x00]);
    edid[8..12].copy_from_slice(&[0x0e, 0x43, 0x01, 0x00]);
    edid[16..25].copy_from_slice(&[
        1,
        36,
        1,
        4,
        0xa5,
        ((w * 254) / 9600).clamp(1, 255) as u8,
        ((h * 254) / 9600).clamp(1, 255) as u8,
        120,
        0x06,
    ]);
    edid[25..35].copy_from_slice(&[0xee, 0x91, 0xa3, 0x54, 0x4c, 0x99, 0x26, 0x0f, 0x50, 0x54]);

    let (hblank, vblank) = (160u32, 45u32);
    let pclk_10khz =
        ((u64::from(w + hblank) * u64::from(h + vblank) * 60) / 10_000).clamp(1, 65535) as u16;
    edid[54..56].copy_from_slice(&pclk_10khz.to_le_bytes());
    let (w_mm, h_mm) = (((w * 254) / 960).min(4095), ((h * 254) / 960).min(4095));
    edid[56..72].copy_from_slice(&[
        (w & 0xff) as u8,
        (hblank & 0xff) as u8,
        (((w >> 8) & 0x0f) << 4 | ((hblank >> 8) & 0x0f)) as u8,
        (h & 0xff) as u8,
        (vblank & 0xff) as u8,
        (((h >> 8) & 0x0f) << 4 | ((vblank >> 8) & 0x0f)) as u8,
        48,
        32,
        (3 << 4) | 6,
        0,
        (w_mm & 0xff) as u8,
        (h_mm & 0xff) as u8,
        (((w_mm >> 8) & 0x0f) << 4 | ((h_mm >> 8) & 0x0f)) as u8,
        0,
        0,
        0x1e,
    ]);
    edid[75] = 0xfc;
    edid[77..90].copy_from_slice(b"Crucible\n    ");
    edid[93..101].copy_from_slice(&[0xfd, 0, 30, 144, 15, 255, 60, 0x01]);
    edid[111] = 0x10;
    edid[127] = 0u8.wrapping_sub(edid[..127].iter().fold(0u8, |a, &b| a.wrapping_add(b)));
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
    let copy_h = rh.min(res.height.saturating_sub(ry)) as usize;
    let row_bytes = (rw.min(res.width.saturating_sub(rx)) as usize) * 4;
    let mut row_buf = vec![0u8; row_bytes];
    for row in 0..copy_h {
        let mut src_off = (offset as usize) + row * stride;
        let mut dst_pos = 0;
        for entry in &res.backing {
            let elen = entry.length as usize;
            if src_off >= elen {
                src_off -= elen;
                continue;
            }
            let take = (elen - src_off).min(row_bytes - dst_pos);
            let _ = mem.read_slice(
                entry.addr + src_off as u64,
                &mut row_buf[dst_pos..dst_pos + take],
            );
            dst_pos += take;
            src_off = 0;
            if dst_pos >= row_bytes {
                break;
            }
        }
        let dst_off = ((ry as usize) + row) * stride + (rx as usize) * 4;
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

fn convert_row_to_rgba(format: u32, src: &[u8], dst: &mut [u8]) {
    let ((s_px, _), (d_px, _)) = (src.as_chunks::<4>(), dst.as_chunks_mut::<4>());
    match format {
        FORMAT_R8G8B8A8_UNORM => dst.copy_from_slice(src),
        FORMAT_R8G8B8X8_UNORM => {
            for (s, d) in s_px.iter().zip(d_px.iter_mut()) {
                *d = [s[0], s[1], s[2], 0xff];
            }
        }
        FORMAT_B8G8R8A8_UNORM => {
            for (s, d) in s_px.iter().zip(d_px.iter_mut()) {
                *d = [s[2], s[1], s[0], s[3]];
            }
        }
        FORMAT_B8G8R8X8_UNORM => {
            for (s, d) in s_px.iter().zip(d_px.iter_mut()) {
                *d = [s[2], s[1], s[0], 0xff];
            }
        }
        FORMAT_A8R8G8B8_UNORM | FORMAT_X8R8G8B8_UNORM => {
            let opaque = format == FORMAT_X8R8G8B8_UNORM;
            for (s, d) in s_px.iter().zip(d_px.iter_mut()) {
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
    use crate::virtio::virgl::RetiredFence;

    #[test]
    fn edid_1_4_has_valid_header_checksum_and_resolution() {
        let edid = generate_edid_1_4(1920, 1080);
        assert_eq!(
            &edid[0..8],
            &[0x00, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0x00]
        );
        assert_eq!(edid.iter().fold(0u8, |a, &b| a.wrapping_add(b)), 0);
        let h_active = u32::from(edid[56]) | ((u32::from(edid[58] >> 4)) << 8);
        let v_active = u32::from(edid[59]) | ((u32::from(edid[61] >> 4)) << 8);
        assert_eq!((h_active, v_active), (1920, 1080));
    }

    #[test]
    fn fence_retirement_handles_per_context_and_32bit_wrap() {
        // Per-context 64-bit fences must match ctx_id, ring_idx, and timeline.
        let r_ctx = RetiredFence {
            ctx_id: 2,
            ring_idx: 1,
            fence_id: 100,
            per_context: true,
        };
        assert!(fence_is_retired(true, 2, 1, 99, r_ctx));
        assert!(fence_is_retired(true, 2, 1, 100, r_ctx));
        assert!(!fence_is_retired(true, 2, 1, 101, r_ctx));
        assert!(!fence_is_retired(true, 2, 0, 100, r_ctx));
        assert!(!fence_is_retired(false, 0, 0, 100, r_ctx));

        // Legacy 32-bit wrap-around: backend_id = u32::MAX, retired = 2.
        let r_wrap = RetiredFence {
            ctx_id: 0,
            ring_idx: 0,
            fence_id: 2,
            per_context: false,
        };
        assert!(fence_is_retired(false, 0, 0, u64::from(u32::MAX), r_wrap));
        assert!(!fence_is_retired(false, 0, 0, 3, r_wrap));
    }

    #[test]
    fn translate_guest_iovecs_rejects_oversized_counts_and_tseg() {
        use crate::memory::GuestMemory;

        let mem = Arc::new(GuestMemory::new(4 * 1024 * 1024).unwrap());
        mem.set_protected_tseg_size(1024 * 1024);
        let dma = mem.dma_view();

        assert!(VirtioGpu::translate_guest_iovecs(&[0u8; 16], 1_000_000, &dma).is_none());

        let mut tseg_entry = [0u8; 16];
        tseg_entry[0..8].copy_from_slice(&0x30_0000u64.to_le_bytes());
        tseg_entry[8..12].copy_from_slice(&4096u32.to_le_bytes());
        assert!(VirtioGpu::translate_guest_iovecs(&tseg_entry, 1, &dma).is_none());

        let mut ok_entry = [0u8; 16];
        ok_entry[0..8].copy_from_slice(&0x10_0000u64.to_le_bytes());
        ok_entry[8..12].copy_from_slice(&4096u32.to_le_bytes());
        let iovs = VirtioGpu::translate_guest_iovecs(&ok_entry, 1, &dma).unwrap();
        assert_eq!(iovs.0.len(), 1);
        assert_eq!(iovs.0[0].iov_len, 4096);
    }
}

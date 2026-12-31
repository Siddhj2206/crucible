//! Modern VirtIO 1.2 GPU 2D + 3D device (`virtio-gpu`, device ID 16) with Virgl2/Venus 3D,
//! `RESOURCE_BLOB` KVM slot mapping, async fences, EDID 1.4 resize, hardware cursor, and
//! versioned multi-plane DMA-BUF / memfd scanout delivery.

#![allow(
    unsafe_code,
    reason = "Audited GuestMemoryMmap iovec translation and dynamic KVM blob slot mapping"
)]

use std::collections::HashMap;
use std::fs::File;
use std::os::fd::{AsRawFd, OwnedFd, RawFd};
use std::os::unix::fs::FileExt;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use parking_lot::Mutex;
use vmm_sys_util::eventfd::EventFd;
use zerocopy::{FromBytes, Immutable, IntoBytes, KnownLayout};

use crate::cua::{DamageRect, FrameSurface, ReadbackResult};
use crate::error::Result;
use crate::kvm::{KvmSlotLease, KvmSlotManager};
use crate::memory::DmaMemory;
use crate::virtio::virgl::{
    DmaBufPlane, ExportedDmaBuf, RetiredFence, Transfer3dArgs, VirglBox, VirglRenderer,
    VirglResourceCreateArgs, VirglResourceCreateBlobArgs,
};
use crate::virtio::{
    HostEventWake, QueueLimits, VIRTIO_DEVICE_GPU, VIRTIO_F_VERSION_1, ValidatedDesc, VirtQueue,
    VirtioDevice, write_to_descs,
};

const VIRTIO_GPU_F_VIRGL: u64 = 1 << 0;
const VIRTIO_GPU_F_EDID: u64 = 1 << 1;
const VIRTIO_GPU_F_RESOURCE_BLOB: u64 = 1 << 3;
const VIRTIO_GPU_F_CONTEXT_INIT: u64 = 1 << 4;
const VIRTIO_GPU_FLAG_FENCE: u32 = 1 << 0;
const VIRTIO_GPU_FLAG_INFO_RING_IDX: u32 = 1 << 1;
const VIRTIO_GPU_EVENT_DISPLAY: u32 = 1 << 0;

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

const CTRL_HDR_SIZE: usize = std::mem::size_of::<CtrlHdr>();
const MAX_TOTAL_GPU_RESOURCE_BYTES: usize = 512 * 1024 * 1024;
pub const GPU_SHM_BAR_SIZE: u64 = 4 * 1024 * 1024 * 1024;

// Wire structs (all little-endian on x86_64)
#[repr(C)]
#[derive(Clone, Copy, Default, FromBytes, IntoBytes, Immutable, KnownLayout)]
struct CtrlHdr {
    cmd_type: u32,
    flags: u32,
    fence_id: u64,
    ctx_id: u32,
    ring_idx: u8,
    pad: [u8; 3],
}

#[repr(C)]
#[derive(Clone, Copy, Default, FromBytes, IntoBytes, Immutable, KnownLayout)]
struct GpuRect {
    x: u32,
    y: u32,
    width: u32,
    height: u32,
}
impl From<GpuRect> for DamageRect {
    fn from(r: GpuRect) -> Self {
        Self {
            x: r.x,
            y: r.y,
            width: r.width,
            height: r.height,
        }
    }
}

#[repr(C)]
#[derive(Clone, Copy, FromBytes, Immutable, KnownLayout)]
struct MemEntry {
    addr: u64,
    length: u32,
    _pad: u32,
}

#[repr(C)]
#[derive(Clone, Copy, FromBytes, Immutable, KnownLayout)]
struct CmdSetScanoutBlob {
    r: GpuRect,
    scanout_id: u32,
    res_id: u32,
    width: u32,
    height: u32,
    format: u32,
    _pad: u32,
    strides: [u32; 4],
    offsets: [u32; 4],
}

#[repr(C)]
#[derive(Clone, Copy, FromBytes, Immutable, KnownLayout)]
struct CmdTransfer3d {
    box_: VirglBox,
    offset: u64,
    res_id: u32,
    level: u32,
    stride: u32,
    layer_stride: u32,
}

#[repr(C)]
#[derive(Clone, Copy, FromBytes, Immutable, KnownLayout)]
struct CmdCreateBlob {
    res_id: u32,
    blob_mem: u32,
    blob_flags: u32,
    nr_entries: u32,
    blob_id: u64,
    size: u64,
}

#[repr(C)]
#[derive(Clone, Copy, Default, IntoBytes, Immutable, KnownLayout)]
struct DisplayOne {
    r: GpuRect,
    enabled: u32,
    flags: u32,
}

fn parse_body<T: FromBytes>(body: &[u8]) -> std::result::Result<T, u32> {
    T::read_from_prefix(body)
        .map(|(v, _)| v)
        .map_err(|_| RESP_ERR_INVALID_PARAMETER)
}

fn resp_with<T: IntoBytes + Immutable>(resp_type: u32, payload: &T) -> Vec<u8> {
    let hdr = CtrlHdr {
        cmd_type: resp_type,
        ..Default::default()
    };
    let mut out = Vec::with_capacity(CTRL_HDR_SIZE + std::mem::size_of_val(payload));
    out.extend_from_slice(hdr.as_bytes());
    out.extend_from_slice(payload.as_bytes());
    out
}

fn make_hdr(resp_type: u32) -> Vec<u8> {
    CtrlHdr {
        cmd_type: resp_type,
        ..Default::default()
    }
    .as_bytes()
    .to_vec()
}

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

pub type GpuEventSink = Arc<dyn Fn(GpuDisplayEvent) + Send + Sync>;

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
        use rustix::fs::{MemfdFlags, SealFlags, fcntl_add_seals, ftruncate, memfd_create};
        let len = (width as usize)
            .checked_mul(height as usize)?
            .checked_mul(4)?;
        if len == 0 {
            return None;
        }
        let fd = memfd_create(
            c"crucible-scanout",
            MemfdFlags::CLOEXEC | MemfdFlags::ALLOW_SEALING,
        )
        .ok()?;
        ftruncate(&fd, len as u64).ok()?;
        fcntl_add_seals(&fd, SealFlags::SHRINK | SealFlags::GROW | SealFlags::SEAL).ok()?;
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

struct GpuResource2D {
    width: u32,
    height: u32,
    format: u32,
    pixels: Vec<u8>,
    // Linux can upload an ARGB cursor as an XRGB dumb buffer. Keep the
    // fourth byte at transfer time, before normalizing the opaque scanout.
    cursor_alpha: Option<Vec<u8>>,
    backing: Vec<(u64, u32)>,
}

impl GpuResource2D {
    fn allocation_size(&self) -> usize {
        self.pixels.len() + self.cursor_alpha.as_ref().map_or(0, Vec::len)
    }

    fn upload_row(&mut self, offset: usize, src: &[u8]) {
        if let Some(alpha) = &mut self.cursor_alpha {
            let index = if self.format == FORMAT_X8R8G8B8_UNORM {
                0
            } else {
                3
            };
            for (a, pixel) in alpha[offset / 4..].iter_mut().zip(src.as_chunks::<4>().0) {
                *a = pixel[index];
            }
        }
        convert_row_to_rgba(
            self.format,
            src,
            &mut self.pixels[offset..offset + src.len()],
        );
    }

    fn cursor_pixels(&self) -> Vec<u8> {
        let mut pixels = self.pixels.clone();
        if let Some(alpha) = &self.cursor_alpha {
            for (pixel, a) in pixels.as_chunks_mut::<4>().0.iter_mut().zip(alpha) {
                pixel[3] = *a;
            }
        }
        pixels
    }
}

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

/// Export identity includes the blob layout, which can change without an
/// unref. Cropping is presentation state and is recomputed on each flip.
#[derive(Clone, Copy, PartialEq, Eq)]
struct ExportKey {
    resource: u32,
    width: u32,
    height: u32,
    fourcc: u32,
    stride: u32,
    offset: u32,
}

#[derive(Default)]
struct ScanoutExports(Vec<(ExportKey, ExportedDmaBuf)>);

impl ScanoutExports {
    fn forget(&mut self, id: u32) {
        self.0.retain(|(key, _)| key.resource != id);
    }

    fn acquire(
        &mut self,
        key: ExportKey,
        export: impl FnOnce() -> Option<ExportedDmaBuf>,
    ) -> Option<ExportedDmaBuf> {
        // A guest can create many resources. Pin at most one rotating set.
        const LIMIT: usize = 3;
        let dma = if let Some(idx) = self.0.iter().position(|(k, _)| *k == key) {
            self.0.remove(idx).1
        } else {
            self.forget(key.resource);
            export()?
        };
        let planes = dma
            .planes
            .iter()
            .map(|p| {
                Some(DmaBufPlane {
                    fd: p.fd.try_clone().ok()?,
                    stride: p.stride,
                    offset: p.offset,
                })
            })
            .collect::<Option<Vec<_>>>();
        if let Some(planes) = planes {
            if self.0.len() == LIMIT {
                self.0.remove(0);
            }
            self.0.push((key, ExportedDmaBuf { planes, ..dma }));
        }
        Some(dma)
    }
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

#[derive(Clone)]
pub struct VirtioGpuHandle {
    pending_resize: Arc<Mutex<Option<(u32, u32)>>>,
    wake_fd: Arc<EventFd>,
}

impl VirtioGpuHandle {
    pub fn request_resize(&self, width: u32, height: u32) {
        *self.pending_resize.lock() =
            Some(((width.clamp(64, 7680) / 2) * 2, height.clamp(64, 4320)));
        let _ = self.wake_fd.write(1);
    }
}

type Active3dScanout = Arc<Mutex<Option<(u32, u32, u32, u32, Option<[u32; 4]>, u64)>>>;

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
    exports: ScanoutExports,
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
            let (rb, active_ref) = (v.readback_handle(), Arc::clone(&active_3d_scanout));
            surface.set_readback(Some(Arc::new(move || {
                let Some((res_id, w, h, fourcc, crop, generation)) = *active_ref.lock() else {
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
            exports: ScanoutExports::default(),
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
        *self.active_3d_scanout.lock() = None;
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
        if let Some(sr) = self.scanout_rect {
            let (x, y) = (sr.x.min(alloc_w), sr.y.min(alloc_h));
            let (w, h) = (
                sr.width.min(alloc_w.saturating_sub(x)),
                sr.height.min(alloc_h.saturating_sub(y)),
            );
            if w > 0 && h > 0 {
                return (x, y, w, h);
            }
        }
        (0, 0, alloc_w, alloc_h)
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
        let key = ExportKey {
            resource: res_id,
            width: fw,
            height: fh,
            fourcc,
            stride,
            offset: res.offset,
        };
        let Some(dma) = self.exports.acquire(key, || {
            virgl.export_dmabuf(res_id, fw, fh, fourcc, stride, res.offset)
        }) else {
            self.scanout_dmabuf_exported_id = None;
            return false;
        };
        let (cx, cy, cw, ch) = self.visible_scanout_rect(dma.width, dma.height);
        let crop =
            (cx != 0 || cy != 0 || cw != dma.width || ch != dma.height).then_some([cx, cy, cw, ch]);
        self.scanout_memfd = None;
        self.scanout_dmabuf_exported_id = Some(res_id);
        let generation = self.next_scanout_gen();
        *self.active_3d_scanout.lock() =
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
        reason = "scanout crop + dirty-rect memfd sync"
    )]
    fn sync_scanout_memfd(
        slot: &mut Option<ScanoutMemfd>,
        scanout_w: u32,
        scanout_h: u32,
        src: &GpuResource2D,
        src_origin_x: u32,
        src_origin_y: u32,
        rect: DamageRect,
    ) -> Option<GpuDisplayEvent> {
        let src_pixels = &src.pixels;
        let src_stride_px = src.width;
        let is_new = slot
            .as_ref()
            .is_none_or(|m| m.width != scanout_w || m.height != scanout_h);
        if is_new {
            *slot = Some(ScanoutMemfd::new(scanout_w, scanout_h)?);
        }
        let copy_rect = if is_new {
            DamageRect {
                x: 0,
                y: 0,
                width: scanout_w,
                height: scanout_h,
            }
        } else {
            rect
        };
        let memfd = slot.as_ref()?;
        {
            let (dst_stride, src_stride) = ((scanout_w as usize) * 4, (src_stride_px as usize) * 4);
            let copy_h = copy_rect.height.min(scanout_h.saturating_sub(copy_rect.y)) as usize;
            let row_bytes =
                (copy_rect.width.min(scanout_w.saturating_sub(copy_rect.x)) as usize) * 4;
            for row in 0..copy_h {
                let dy = (copy_rect.y as usize) + row;
                let s = ((src_origin_y as usize) + dy) * src_stride
                    + ((src_origin_x + copy_rect.x) as usize) * 4;
                let d = dy * dst_stride + (copy_rect.x as usize) * 4;
                if d + row_bytes <= memfd.len && s + row_bytes <= src_pixels.len() {
                    memfd.write_at(d, &src_pixels[s..s + row_bytes]);
                }
            }
        }
        Some(if is_new {
            GpuDisplayEvent::ScanoutMemfd {
                generation: 0,
                fd: memfd.duplicate_fd()?,
                width: scanout_w,
                height: scanout_h,
                stride: scanout_w * 4,
            }
        } else {
            GpuDisplayEvent::Damage(rect)
        })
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
        for chunk in entries_slice.as_chunks::<16>().0.iter().take(nr_entries) {
            let entry = MemEntry::read_from_bytes(chunk).ok()?;
            let len = entry.length as usize;
            if len == 0 {
                continue;
            }
            let slice = mem.get_host_slice(entry.addr, len).ok()?;
            iovs.push(libc::iovec {
                iov_base: slice.ptr_guard_mut().as_ptr().cast(),
                iov_len: len,
            });
        }
        Some(SendIovecs(iovs.into_boxed_slice()))
    }

    fn handle_ctrl(&mut self, req: &[u8], mem: &DmaMemory) -> (Vec<u8>, bool) {
        let Ok((hdr, body)) = CtrlHdr::read_from_prefix(req) else {
            return (make_hdr(RESP_ERR_INVALID_PARAMETER), false);
        };
        let mut is_3d_cmd = false;
        let mut resp = match self.dispatch_ctrl(hdr, body, mem, &mut is_3d_cmd) {
            Ok(Some(bytes)) => bytes,
            Ok(None) => make_hdr(RESP_OK_NODATA),
            Err(code) => make_hdr(code),
        };

        let fenced = (hdr.flags & VIRTIO_GPU_FLAG_FENCE) != 0;
        if fenced && resp.len() >= CTRL_HDR_SIZE {
            let mut rhdr = CtrlHdr::read_from_prefix(&resp)
                .map(|(h, _)| h)
                .unwrap_or_default();
            rhdr.flags = hdr.flags & (VIRTIO_GPU_FLAG_FENCE | VIRTIO_GPU_FLAG_INFO_RING_IDX);
            rhdr.fence_id = hdr.fence_id;
            rhdr.ctx_id = hdr.ctx_id;
            rhdr.ring_idx = hdr.ring_idx;
            resp[..CTRL_HDR_SIZE].copy_from_slice(rhdr.as_bytes());
        }
        let defer_fence = fenced && is_3d_cmd && self.virgl.is_some();
        if self.trace_gpu && !matches!(hdr.cmd_type, CMD_RESOURCE_FLUSH | CMD_TRANSFER_TO_HOST_2D) {
            let rt = u32::read_from_prefix(&resp).map_or(0, |(v, _)| v);
            eprintln!(
                "[virtio-gpu] cmd=0x{:04x} flags=0x{:x} ctx={} fence={} -> resp=0x{rt:04x} defer={defer_fence}",
                hdr.cmd_type, hdr.flags, hdr.ctx_id, hdr.fence_id
            );
        }
        (resp, defer_fence)
    }

    fn dispatch_ctrl(
        &mut self,
        hdr: CtrlHdr,
        body: &[u8],
        mem: &DmaMemory,
        is_3d: &mut bool,
    ) -> std::result::Result<Option<Vec<u8>>, u32> {
        match hdr.cmd_type {
            CMD_GET_DISPLAY_INFO => {
                let mut pmodes = [DisplayOne::default(); 16];
                pmodes[0] = DisplayOne {
                    r: GpuRect {
                        x: 0,
                        y: 0,
                        width: self.width,
                        height: self.height,
                    },
                    enabled: 1,
                    flags: 0,
                };
                Ok(Some(resp_with(RESP_OK_DISPLAY_INFO, &pmodes)))
            }
            CMD_GET_EDID => {
                if parse_body::<u32>(body)? != 0 {
                    return Err(RESP_ERR_INVALID_PARAMETER);
                }
                let mut out = resp_with(RESP_OK_EDID, &[128u32, 0u32]);
                out.extend_from_slice(&generate_edid_1_4(self.width, self.height));
                out.resize(CTRL_HDR_SIZE + 8 + 1024, 0);
                Ok(Some(out))
            }
            CMD_GET_CAPSET_INFO => {
                let idx = parse_body::<u32>(body)? as usize;
                let cap = self
                    .virgl
                    .as_ref()
                    .and_then(|v| v.capsets().get(idx))
                    .ok_or(RESP_ERR_INVALID_PARAMETER)?;
                Ok(Some(resp_with(
                    RESP_OK_CAPSET_INFO,
                    &[cap.id, cap.max_version, cap.max_size, 0u32],
                )))
            }
            CMD_GET_CAPSET => {
                let [cap_id, cap_ver]: [u32; 2] = parse_body(body)?;
                let virgl = self.virgl.as_ref().ok_or(RESP_ERR_UNSPEC)?;
                let data = virgl.fill_caps(cap_id, cap_ver);
                if data.is_empty() {
                    return Err(RESP_ERR_INVALID_PARAMETER);
                }
                let mut out = make_hdr(RESP_OK_CAPSET);
                out.extend_from_slice(&data);
                Ok(Some(out))
            }
            CMD_RESOURCE_CREATE_2D => {
                self.cmd_create_2d(parse_body(body)?)?;
                Ok(None)
            }
            CMD_RESOURCE_CREATE_3D => {
                *is_3d = true;
                self.cmd_create_3d(parse_body(body)?)?;
                Ok(None)
            }
            CMD_RESOURCE_CREATE_BLOB => {
                *is_3d = true;
                self.cmd_create_blob(hdr.ctx_id, body, mem)?;
                Ok(None)
            }
            CMD_RESOURCE_UNREF => {
                let res_id: u32 = parse_body(body)?;
                if let Some(old) = self.resources_2d.remove(&res_id) {
                    self.total_resource_bytes = self
                        .total_resource_bytes
                        .saturating_sub(old.allocation_size());
                }
                if self.resources_3d.contains_key(&res_id) {
                    *is_3d = true;
                    self.unmap_blob_resource(res_id)
                        .map_err(|_| RESP_ERR_UNSPEC)?;
                    if let Some(virgl) = &self.virgl {
                        virgl.resource_detach_iov(res_id);
                        virgl.resource_unref(res_id);
                    }
                    self.exports.forget(res_id);
                    self.resources_3d.remove(&res_id);
                }
                if self.scanout_resource_id == res_id {
                    self.clear_active_scanout();
                }
                Ok(None)
            }
            CMD_SET_SCANOUT => {
                let [x, y, width, height, scanout_id, res_id]: [u32; 6] = parse_body(body)?;
                if scanout_id == 0 {
                    if res_id == 0 {
                        self.clear_active_scanout();
                    } else {
                        self.scanout_resource_id = res_id;
                        self.scanout_rect = (width > 0 && height > 0).then_some(DamageRect {
                            x,
                            y,
                            width,
                            height,
                        });
                        if self.resources_3d.contains_key(&res_id) {
                            *is_3d = true;
                            let _ = self.export_and_emit_dmabuf(res_id);
                        }
                    }
                }
                Ok(None)
            }
            CMD_SET_SCANOUT_BLOB => {
                *is_3d = true;
                let c: CmdSetScanoutBlob = parse_body(body)?;
                if c.scanout_id == 0 {
                    if c.res_id == 0 {
                        self.clear_active_scanout();
                    } else if let Some(res) = self.resources_3d.get_mut(&c.res_id) {
                        self.scanout_resource_id = c.res_id;
                        self.scanout_rect = (c.r.width > 0 && c.r.height > 0).then(|| c.r.into());
                        (res.width, res.height, res.fourcc, res.stride, res.offset) = (
                            c.width,
                            c.height,
                            virtio_format_to_fourcc(c.format),
                            c.strides[0],
                            c.offsets[0],
                        );
                        let (_, _, sw, sh) = self.visible_scanout_rect(c.width, c.height);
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
                        let _ = self.export_and_emit_dmabuf(c.res_id);
                    }
                }
                Ok(None)
            }
            CMD_RESOURCE_ATTACH_BACKING => {
                let [res_id, nr]: [u32; 2] = parse_body(body)?;
                let (nr_entries, entries) = (nr as usize, &body[8..]);
                if let Some(res) = self.resources_2d.get_mut(&res_id) {
                    res.backing.clear();
                    for chunk in entries.as_chunks::<16>().0.iter().take(nr_entries) {
                        if let Ok(e) = MemEntry::read_from_bytes(chunk) {
                            res.backing.push((e.addr, e.length));
                        }
                    }
                    Ok(None)
                } else if self.resources_3d.contains_key(&res_id) {
                    *is_3d = true;
                    let virgl = self.virgl.as_ref().ok_or(RESP_ERR_INVALID_PARAMETER)?;
                    let mut iovs = Self::translate_guest_iovecs(entries, nr_entries, mem)
                        .ok_or(RESP_ERR_INVALID_PARAMETER)?;
                    // SAFETY: `iovs` stays in `GpuResource3D` until detach/unref.
                    unsafe { virgl.resource_attach_iov(res_id, iovs.0.as_mut_ptr(), iovs.0.len()) }
                        .map_err(|_| RESP_ERR_INVALID_PARAMETER)?;
                    if let Some(r) = self.resources_3d.get_mut(&res_id) {
                        r._iovecs = Some(iovs);
                    }
                    Ok(None)
                } else {
                    Err(RESP_ERR_INVALID_RESOURCE_ID)
                }
            }
            CMD_RESOURCE_DETACH_BACKING => {
                let res_id: u32 = parse_body(body)?;
                if let Some(res) = self.resources_2d.get_mut(&res_id) {
                    res.backing.clear();
                } else if let Some(res) = self.resources_3d.get_mut(&res_id) {
                    *is_3d = true;
                    if let Some(virgl) = &self.virgl {
                        virgl.resource_detach_iov(res_id);
                    }
                    res._iovecs = None;
                } else {
                    return Err(RESP_ERR_INVALID_RESOURCE_ID);
                }
                Ok(None)
            }
            CMD_TRANSFER_TO_HOST_2D => {
                let [x, y, width, height, off_lo, off_hi, res_id]: [u32; 7] = parse_body(body)?;
                let offset = u64::from(off_lo) | (u64::from(off_hi) << 32);
                if let Some(res) = self.resources_2d.get_mut(&res_id) {
                    transfer_to_host_2d(
                        res,
                        GpuRect {
                            x,
                            y,
                            width,
                            height,
                        },
                        offset,
                        mem,
                    );
                } else if self.resources_3d.contains_key(&res_id) {
                    *is_3d = true;
                    let virgl = self.virgl.as_ref().ok_or(RESP_ERR_UNSPEC)?;
                    let _ = virgl.transfer_3d(
                        true,
                        Transfer3dArgs {
                            res_id,
                            ctx_id: hdr.ctx_id,
                            level: 0,
                            stride: 0,
                            layer_stride: 0,
                            box_: VirglBox {
                                x,
                                y,
                                z: 0,
                                w: width,
                                h: height,
                                d: 1,
                            },
                            offset,
                        },
                    );
                } else {
                    return Err(RESP_ERR_INVALID_RESOURCE_ID);
                }
                Ok(None)
            }
            CMD_TRANSFER_TO_HOST_3D | CMD_TRANSFER_FROM_HOST_3D => {
                *is_3d = true;
                let c: CmdTransfer3d = parse_body(body)?;
                let virgl = self.virgl.as_ref().ok_or(RESP_ERR_UNSPEC)?;
                virgl
                    .transfer_3d(
                        hdr.cmd_type == CMD_TRANSFER_TO_HOST_3D,
                        Transfer3dArgs {
                            res_id: c.res_id,
                            ctx_id: hdr.ctx_id,
                            level: c.level,
                            stride: c.stride,
                            layer_stride: c.layer_stride,
                            box_: c.box_,
                            offset: c.offset,
                        },
                    )
                    .map_err(|_| RESP_ERR_INVALID_PARAMETER)?;
                Ok(None)
            }
            CMD_SUBMIT_3D => {
                *is_3d = true;
                let size = parse_body::<u32>(body)? as usize;
                let virgl = self.virgl.as_ref().ok_or(RESP_ERR_INVALID_PARAMETER)?;
                let slice = body.get(8..8 + size).ok_or(RESP_ERR_INVALID_PARAMETER)?;
                virgl
                    .submit_cmd(hdr.ctx_id, slice)
                    .map_err(|_| RESP_ERR_INVALID_PARAMETER)?;
                Ok(None)
            }
            CMD_CTX_CREATE => {
                *is_3d = true;
                let [nlen, ctx_init]: [u32; 2] = parse_body(body)?;
                let virgl = self.virgl.as_ref().ok_or(RESP_ERR_UNSPEC)?;
                let name = &body[8..(8 + (nlen as usize).min(64)).min(body.len())];
                virgl
                    .context_create(hdr.ctx_id, ctx_init, name)
                    .map_err(|_| RESP_ERR_INVALID_CONTEXT_ID)?;
                Ok(None)
            }
            CMD_CTX_DESTROY => {
                *is_3d = true;
                self.virgl
                    .as_ref()
                    .ok_or(RESP_ERR_UNSPEC)?
                    .context_destroy(hdr.ctx_id);
                Ok(None)
            }
            CMD_CTX_ATTACH_RESOURCE | CMD_CTX_DETACH_RESOURCE => {
                *is_3d = true;
                let res_id: u32 = parse_body(body)?;
                let virgl = self.virgl.as_ref().ok_or(RESP_ERR_UNSPEC)?;
                if hdr.cmd_type == CMD_CTX_ATTACH_RESOURCE {
                    virgl.ctx_attach_resource(hdr.ctx_id, res_id);
                } else {
                    virgl.ctx_detach_resource(hdr.ctx_id, res_id);
                }
                Ok(None)
            }
            CMD_RESOURCE_MAP_BLOB => {
                *is_3d = true;
                let [res_id, _, lo, hi]: [u32; 4] = parse_body(body)?;
                Ok(Some(self.handle_map_blob(
                    res_id,
                    u64::from(lo) | (u64::from(hi) << 32),
                )?))
            }
            CMD_RESOURCE_UNMAP_BLOB => {
                *is_3d = true;
                let res_id: u32 = parse_body(body)?;
                if !self.resources_3d.contains_key(&res_id) {
                    return Err(RESP_ERR_INVALID_RESOURCE_ID);
                }
                self.unmap_blob_resource(res_id)
                    .map_err(|_| RESP_ERR_UNSPEC)?;
                Ok(None)
            }
            CMD_RESOURCE_FLUSH => {
                let [x, y, width, height, res_id]: [u32; 5] = parse_body(body)?;
                *is_3d = self.cmd_flush(
                    DamageRect {
                        x,
                        y,
                        width,
                        height,
                    },
                    res_id,
                )?;
                Ok(None)
            }
            CMD_UPDATE_CURSOR => {
                self.cmd_update_cursor(parse_body(body)?);
                Ok(None)
            }
            CMD_MOVE_CURSOR => {
                let [_, x, y, _]: [u32; 4] = parse_body(body)?;
                self.emit(GpuDisplayEvent::CursorMove {
                    x: x as i32,
                    y: y as i32,
                    visible: self.cursor_visible,
                });
                Ok(None)
            }
            _ => Err(RESP_ERR_UNSPEC),
        }
    }

    fn cmd_create_2d(
        &mut self,
        [res_id, format, width, height]: [u32; 4],
    ) -> std::result::Result<(), u32> {
        if res_id == 0 || width == 0 || height == 0 || width > 8192 || height > 8192 {
            return Err(RESP_ERR_INVALID_PARAMETER);
        }
        let byte_len = (width as usize)
            .checked_mul(height as usize)
            .and_then(|n| n.checked_mul(4))
            .ok_or(RESP_ERR_INVALID_PARAMETER)?;
        // VirtIO cursor resources are 64 by 64. Never allocate an extra
        // plane for desktop-sized resources.
        let cursor_x = (width, height) == (64, 64)
            && matches!(
                format,
                FORMAT_B8G8R8X8_UNORM | FORMAT_R8G8B8X8_UNORM | FORMAT_X8R8G8B8_UNORM
            );
        let prev = self
            .resources_2d
            .get(&res_id)
            .map_or(0, GpuResource2D::allocation_size);
        let next_total = self
            .total_resource_bytes
            .saturating_sub(prev)
            .saturating_add(byte_len + if cursor_x { byte_len / 4 } else { 0 });
        if next_total > MAX_TOTAL_GPU_RESOURCE_BYTES {
            return Err(RESP_ERR_UNSPEC);
        }
        let mut pixels = Vec::new();
        pixels
            .try_reserve_exact(byte_len)
            .map_err(|_| RESP_ERR_UNSPEC)?;
        pixels.resize(byte_len, 0);
        self.total_resource_bytes = next_total;
        self.resources_2d.insert(
            res_id,
            GpuResource2D {
                width,
                height,
                format,
                pixels,
                cursor_alpha: cursor_x.then(|| vec![0; byte_len / 4]),
                backing: Vec::new(),
            },
        );
        Ok(())
    }

    fn cmd_create_3d(&mut self, args: VirglResourceCreateArgs) -> std::result::Result<(), u32> {
        let virgl = self.virgl.as_ref().ok_or(RESP_ERR_UNSPEC)?;
        virgl
            .resource_create_3d(args)
            .map_err(|_| RESP_ERR_INVALID_PARAMETER)?;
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
        Ok(())
    }

    fn cmd_create_blob(
        &mut self,
        ctx_id: u32,
        body: &[u8],
        mem: &DmaMemory,
    ) -> std::result::Result<(), u32> {
        let virgl = self.virgl.as_ref().ok_or(RESP_ERR_UNSPEC)?;
        let (c, rest) =
            CmdCreateBlob::read_from_prefix(body).map_err(|_| RESP_ERR_INVALID_PARAMETER)?;
        let iovecs = if c.nr_entries > 0 {
            Some(
                Self::translate_guest_iovecs(rest, c.nr_entries as usize, mem)
                    .ok_or(RESP_ERR_INVALID_PARAMETER)?,
            )
        } else {
            None
        };
        let (iov_ptr, num_iovs) = iovecs
            .as_ref()
            .map_or((std::ptr::null(), 0), |v| (v.0.as_ptr(), v.0.len() as u32));
        let args = VirglResourceCreateBlobArgs {
            res_handle: c.res_id,
            ctx_id,
            blob_mem: c.blob_mem,
            blob_flags: c.blob_flags,
            blob_id: c.blob_id,
            size: c.size,
            iovecs: iov_ptr,
            num_iovs,
        };
        // SAFETY: `iovecs` is stored inside `GpuResource3D` until unref.
        unsafe { virgl.resource_create_blob(&args) }.map_err(|_| RESP_ERR_INVALID_PARAMETER)?;
        self.resources_3d.insert(
            c.res_id,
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
        Ok(())
    }

    fn cmd_flush(&mut self, r: DamageRect, res_id: u32) -> std::result::Result<bool, u32> {
        if let Some(res) = self.resources_2d.get(&res_id) {
            if res_id == self.scanout_resource_id {
                *self.active_3d_scanout.lock() = None;
                let (sx, sy, sw, sh) = self.visible_scanout_rect(res.width, res.height);
                if let Some(rect) = clip_damage(r, sx, sy, sw, sh) {
                    // Firmware flushes individual glyphs. Borrow only the damaged rows,
                    // keeping the guest's resource in place even on a new scanout.
                    self.surface.publish_scanout_damage(
                        sw,
                        sh,
                        &res.pixels,
                        res.width,
                        sx,
                        sy,
                        rect,
                    );
                    self.scanout_dmabuf_exported_id = None;
                    if let Some(mut event) =
                        Self::sync_scanout_memfd(&mut self.scanout_memfd, sw, sh, res, sx, sy, rect)
                    {
                        if let GpuDisplayEvent::ScanoutMemfd { generation, .. } = &mut event {
                            *generation = self.next_scanout_gen();
                        }
                        self.emit(event);
                    }
                }
            }
            return Ok(false);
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
            return Ok(true);
        }
        Err(RESP_ERR_INVALID_RESOURCE_ID)
    }

    fn cmd_update_cursor(&mut self, [_, x, y, _, res_id, hot_x, hot_y, _]: [u32; 8]) {
        let (x, y) = (x as i32, y as i32);
        if res_id == 0 {
            self.cursor_visible = false;
            self.emit(GpuDisplayEvent::CursorMove {
                x,
                y,
                visible: false,
            });
        } else if let Some((width, height, rgba)) = self
            .resources_2d
            .get(&res_id)
            .map(|r| (r.width, r.height, r.cursor_pixels()))
            .or_else(|| self.virgl.as_ref().and_then(|v| v.get_cursor_rgba(res_id)))
        {
            self.cursor_visible = true;
            self.emit(GpuDisplayEvent::CursorDefine {
                width,
                height,
                hot_x: hot_x as i32,
                hot_y: hot_y as i32,
                rgba,
            });
            self.emit(GpuDisplayEvent::CursorMove {
                x,
                y,
                visible: true,
            });
        }
    }

    fn handle_map_blob(&mut self, res_id: u32, offset: u64) -> std::result::Result<Vec<u8>, u32> {
        if !self.resources_3d.contains_key(&res_id) {
            return Err(RESP_ERR_INVALID_RESOURCE_ID);
        }
        if self
            .resources_3d
            .get(&res_id)
            .is_some_and(|r| r.mapped_blob.is_some())
        {
            self.unmap_blob_resource(res_id)
                .map_err(|_| RESP_ERR_UNSPEC)?;
        }
        let (Some(virgl), Some(cfg)) = (&self.virgl, &self.gpu_3d) else {
            return Err(RESP_ERR_UNSPEC);
        };
        let shm_base = cfg.shm_base_gpa.load(Ordering::Acquire);
        if shm_base == 0 || (offset & 0xfff) != 0 || offset >= cfg.shm_size {
            return Err(RESP_ERR_INVALID_PARAMETER);
        }
        let (host_ptr, size, map_info) = virgl.resource_map(res_id).map_err(|_| RESP_ERR_UNSPEC)?;
        let Some(aligned_size) = size
            .checked_add(0xfff)
            .map(|s| s & !0xfff)
            .filter(|&s| s > 0)
        else {
            let _ = virgl.resource_unmap(res_id);
            return Err(RESP_ERR_INVALID_PARAMETER);
        };
        let Some(gpa) = offset
            .checked_add(aligned_size)
            .filter(|&e| e <= cfg.shm_size)
            .and_then(|_| shm_base.checked_add(offset))
        else {
            let _ = virgl.resource_unmap(res_id);
            return Err(RESP_ERR_INVALID_PARAMETER);
        };
        // SAFETY: `host_ptr` stays mapped until `unmap_blob_resource` unmaps `lease` from KVM first.
        let Ok(lease) = (unsafe {
            cfg.kvm_slots
                .map_region(gpa, host_ptr as u64, aligned_size, false)
        }) else {
            let _ = virgl.resource_unmap(res_id);
            return Err(RESP_ERR_UNSPEC);
        };
        if let Some(res) = self.resources_3d.get_mut(&res_id) {
            res.mapped_blob = Some(lease);
        }
        Ok(resp_with(RESP_OK_MAP_INFO, &[map_info, 0u32]))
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
            if retired.iter().any(|r| {
                fence_is_retired(
                    pf.per_context,
                    pf.ctx_id,
                    pf.ring_idx,
                    pf.backend_fence_id,
                    *r,
                )
            }) {
                let done = self.pending_fences.remove(i);
                let written = write_to_descs(&done.resp_descs, &done.resp_bytes, mem).unwrap_or(0);
                completed_any |= ctrlq.push_used(mem, done.head, written).unwrap_or(false);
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
    r: RetiredFence,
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
        if let Some(v) = &self.virgl {
            f |= VIRTIO_GPU_F_VIRGL;
            if v.supports_blob() {
                f |= VIRTIO_GPU_F_RESOURCE_BLOB;
            }
            if v.supports_context_init() {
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
        let num_capsets = self.virgl.as_ref().map_or(0, |v| v.capsets().len() as u32);
        let cfg = [self.events_read, 0, 1, num_capsets];
        let bytes = cfg.as_bytes();
        for (i, dst) in data.iter_mut().enumerate() {
            *dst = bytes.get(offset as usize + i).copied().unwrap_or(0);
        }
    }

    fn config_write(&mut self, offset: u64, data: &[u8]) {
        if offset == 4
            && let Ok((clear, _)) = u32::read_from_prefix(data)
        {
            self.events_read &= !clear;
        }
    }

    fn reset(&mut self) {
        if self.unmap_all_blobs().is_ok()
            && let Some(v) = &self.virgl
        {
            v.reset();
        }
        self.resources_2d.clear();
        self.exports = ScanoutExports::default();
        self.resources_3d.clear();
        self.pending_fences.clear();
        self.next_backend_fence = 1;
        self.next_legacy_fence = 1;
        self.total_resource_bytes = 0;
        self.scanout_resource_id = 0;
        self.scanout_rect = None;
        self.scanout_dmabuf_exported_id = None;
        *self.active_3d_scanout.lock() = None;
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
        if let Some((w, h)) = self.pending_resize.lock().take()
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

            if defer_fence
                && queue_idx == 0
                && let Ok((hdr, _)) = CtrlHdr::read_from_prefix(&req_buf)
            {
                let ring_idx = ((hdr.flags & VIRTIO_GPU_FLAG_INFO_RING_IDX) != 0)
                    .then_some(u32::from(hdr.ring_idx));
                let per_context = ring_idx.is_some();
                let backend_fence_id = self.allocate_backend_fence(per_context);
                if self.virgl.as_ref().is_some_and(|v| {
                    v.create_fence(backend_fence_id, hdr.ctx_id, ring_idx)
                        .is_ok()
                }) {
                    self.pending_fences.push(PendingFence {
                        head,
                        resp_descs,
                        resp_bytes: resp,
                        ctx_id: if per_context { hdr.ctx_id } else { 0 },
                        ring_idx: ring_idx.unwrap_or(0),
                        backend_fence_id,
                        per_context,
                    });
                    continue;
                }
                resp = make_hdr(RESP_ERR_UNSPEC);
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
    let (x0, y0) = (r.x.max(sx), r.y.max(sy));
    let (x1, y1) = (
        r.x.saturating_add(r.width).min(sx.saturating_add(sw)),
        r.y.saturating_add(r.height).min(sy.saturating_add(sh)),
    );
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

/// Generates a standards-compliant 128-byte EDID 1.4 block for `(width, height)` at 60 Hz.
pub fn generate_edid_1_4(width: u32, height: u32) -> [u8; 128] {
    let (w, h) = (width.clamp(64, 4095), height.clamp(64, 4095));
    let mut edid = [0u8; 128];
    edid[0..12].copy_from_slice(&[
        0x00, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0x00, 0x0e, 0x43, 0x01, 0x00,
    ]);
    edid[16..35].copy_from_slice(&[
        1,
        36,
        1,
        4,
        0xa5,
        ((w * 254) / 9600).clamp(1, 255) as u8,
        ((h * 254) / 9600).clamp(1, 255) as u8,
        120,
        0x06,
        0xee,
        0x91,
        0xa3,
        0x54,
        0x4c,
        0x99,
        0x26,
        0x0f,
        0x50,
        0x54,
    ]);
    let (hblank, vblank) = (160u32, 45u32);
    let pclk =
        ((u64::from(w + hblank) * u64::from(h + vblank) * 60) / 10_000).clamp(1, 65535) as u16;
    edid[54..56].copy_from_slice(&pclk.to_le_bytes());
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

fn transfer_to_host_2d(res: &mut GpuResource2D, r: GpuRect, offset: u64, mem: &DmaMemory) {
    if res.backing.is_empty() || r.width == 0 || r.height == 0 {
        return;
    }
    let stride = (res.width as usize) * 4;
    let copy_h = r.height.min(res.height.saturating_sub(r.y)) as usize;
    let row_bytes = (r.width.min(res.width.saturating_sub(r.x)) as usize) * 4;
    let mut row_buf = vec![0u8; row_bytes];
    for row in 0..copy_h {
        let mut src_off = (offset as usize) + row * stride;
        let mut dst_pos = 0;
        for &(addr, length) in &res.backing {
            let elen = length as usize;
            if src_off >= elen {
                src_off -= elen;
                continue;
            }
            let take = (elen - src_off).min(row_bytes - dst_pos);
            let _ = mem.read_slice(addr + src_off as u64, &mut row_buf[dst_pos..dst_pos + take]);
            dst_pos += take;
            src_off = 0;
            if dst_pos >= row_bytes {
                break;
            }
        }
        let dst_off = ((r.y as usize) + row) * stride + (r.x as usize) * 4;
        if dst_off + row_bytes > res.pixels.len() {
            break;
        }
        res.upload_row(dst_off, &row_buf);
    }
}

fn convert_row_to_rgba(format: u32, src: &[u8], dst: &mut [u8]) {
    let ((s_px, _), (d_px, _)) = (src.as_chunks::<4>(), dst.as_chunks_mut::<4>());
    match format {
        FORMAT_R8G8B8X8_UNORM => {
            for (s, d) in s_px.iter().zip(d_px) {
                *d = [s[0], s[1], s[2], 0xff];
            }
        }
        FORMAT_B8G8R8A8_UNORM => {
            for (s, d) in s_px.iter().zip(d_px) {
                *d = [s[2], s[1], s[0], s[3]];
            }
        }
        FORMAT_B8G8R8X8_UNORM => {
            for (s, d) in s_px.iter().zip(d_px) {
                *d = [s[2], s[1], s[0], 0xff];
            }
        }
        FORMAT_A8R8G8B8_UNORM => {
            for (s, d) in s_px.iter().zip(d_px) {
                *d = [s[1], s[2], s[3], s[0]];
            }
        }
        FORMAT_X8R8G8B8_UNORM => {
            for (s, d) in s_px.iter().zip(d_px) {
                *d = [s[1], s[2], s[3], 0xff];
            }
        }
        _ => dst.copy_from_slice(src),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn xrgb_cursor_preserves_guest_alpha_without_affecting_scanout() {
        let surface = Arc::new(FrameSurface::new(64, 64));
        let (mut gpu, _) = VirtioGpu::new_with_handle(64, 64, surface, None);
        gpu.cmd_create_2d([1, FORMAT_B8G8R8X8_UNORM, 64, 64])
            .unwrap();
        let res = gpu.resources_2d.get_mut(&1).unwrap();
        res.upload_row(256, &[0, 0, 0, 0, 1, 2, 3, 127, 0, 0, 0, 255]);
        assert_eq!(
            &res.cursor_pixels()[256..268],
            &[0, 0, 0, 0, 3, 2, 1, 127, 0, 0, 0, 255]
        );
        assert_eq!(
            &res.pixels[256..268],
            &[0, 0, 0, 255, 3, 2, 1, 255, 0, 0, 0, 255]
        );
    }

    #[test]
    fn glyph_flush_updates_only_damaged_pixels_in_both_outputs() {
        let surface = Arc::new(FrameSurface::new(4, 2));
        let (mut gpu, _) = VirtioGpu::new_with_handle(4, 2, surface.clone(), None);
        gpu.cmd_create_2d([1, FORMAT_R8G8B8X8_UNORM, 4, 2]).unwrap();
        gpu.scanout_resource_id = 1;
        let glyph = DamageRect {
            x: 2,
            y: 1,
            width: 1,
            height: 1,
        };
        gpu.cmd_flush(glyph, 1).unwrap();
        let res = gpu.resources_2d.get_mut(&1).unwrap();
        res.pixels.fill(42);
        gpu.cmd_flush(glyph, 1).unwrap();
        let mut expected = [0; 32];
        expected[24..28].fill(42);
        let mut actual = [0; 32];
        gpu.scanout_memfd
            .as_ref()
            .unwrap()
            .file
            .read_exact_at(&mut actual, 0)
            .unwrap();
        assert_eq!(actual, expected);
        assert_eq!(surface.snapshot_rgba().3, expected);
    }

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
    fn rotating_scanouts_export_once_per_layout_and_resource_lifetime() {
        let mut pool = ScanoutExports::default();
        let key = ExportKey {
            resource: 1,
            width: 640,
            height: 480,
            fourcc: DRM_FORMAT_XRGB8888,
            stride: 2560,
            offset: 0,
        };
        let count = std::cell::Cell::new(0);
        let export = || {
            count.set(count.get() + 1);
            Some(ExportedDmaBuf {
                width: 640,
                height: 480,
                fourcc: key.fourcc,
                modifier: 0,
                y0_top: true,
                planes: vec![DmaBufPlane {
                    fd: File::open("/dev/null").unwrap().into(),
                    stride: 2560,
                    offset: 0,
                }],
            })
        };
        for resource in [1, 2, 3, 1, 2, 3] {
            pool.acquire(ExportKey { resource, ..key }, export).unwrap();
        }
        assert_eq!(count.get(), 3);
        pool.acquire(
            ExportKey {
                stride: 4096,
                ..key
            },
            export,
        )
        .unwrap();
        pool.forget(2);
        pool.acquire(ExportKey { resource: 2, ..key }, export)
            .unwrap();
        pool.acquire(ExportKey { resource: 4, ..key }, export)
            .unwrap();
        assert_eq!(count.get(), 6);
        assert_eq!(pool.0.len(), 3);
    }

    #[test]
    fn fence_retirement_handles_per_context_and_32bit_wrap() {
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

        let mut entry = [0u8; 16];
        entry[0..8].copy_from_slice(&0x30_0000u64.to_le_bytes());
        entry[8..12].copy_from_slice(&4096u32.to_le_bytes());
        assert!(VirtioGpu::translate_guest_iovecs(&entry, 1, &dma).is_none());

        entry[0..8].copy_from_slice(&0x10_0000u64.to_le_bytes());
        let iovs = VirtioGpu::translate_guest_iovecs(&entry, 1, &dma).unwrap();
        assert_eq!((iovs.0.len(), iovs.0[0].iov_len), (1, 4096));
    }
}

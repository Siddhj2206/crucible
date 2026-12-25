//! Modern VirtIO 1.2 GPU 2D device (`virtio-gpu`, device ID 16) with:
//! - `VIRTIO_GPU_F_EDID` dynamic guest display resize (EDID 1.4 DTD + config IRQ)
//! - Hardware cursor plane (`UPDATE_CURSOR` / `MOVE_CURSOR`)
//! - Shared `memfd` zero-copy 2D scanout buffer for Crucible's native `display.sock`
//! - Event-driven `DamageRect` publishing into `cua::FrameSurface`

#![allow(
    unsafe_code,
    reason = "Audited memfd_create + ftruncate + fcntl(F_ADD_SEALS) for zero-copy 2D scanout buffer"
)]

use std::collections::HashMap;
use std::fs::File;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::fs::FileExt;
use std::sync::{Arc, Mutex};

use vmm_sys_util::eventfd::EventFd;

use crate::cua::{DamageRect, FrameSurface};
use crate::error::Result;
use crate::memory::GuestMemory;
use crate::virtio::{
    HostEventWake, VIRTIO_DEVICE_GPU, VIRTIO_F_VERSION_1, VIRTQ_DESC_F_WRITE, VirtQueue,
    VirtioDevice,
};

// VirtIO GPU feature flags
const VIRTIO_GPU_F_EDID: u64 = 1 << 1;

// VirtIO GPU config events
const VIRTIO_GPU_EVENT_DISPLAY: u32 = 1 << 0;

// VirtIO GPU 2D & cursor commands
const CMD_GET_DISPLAY_INFO: u32 = 0x0100;
const CMD_RESOURCE_CREATE_2D: u32 = 0x0101;
const CMD_RESOURCE_UNREF: u32 = 0x0102;
const CMD_SET_SCANOUT: u32 = 0x0103;
const CMD_RESOURCE_FLUSH: u32 = 0x0104;
const CMD_TRANSFER_TO_HOST_2D: u32 = 0x0105;
const CMD_RESOURCE_ATTACH_BACKING: u32 = 0x0106;
const CMD_RESOURCE_DETACH_BACKING: u32 = 0x0107;
const CMD_GET_EDID: u32 = 0x010a;
const CMD_UPDATE_CURSOR: u32 = 0x0300;
const CMD_MOVE_CURSOR: u32 = 0x0301;

// VirtIO GPU responses
const RESP_OK_NODATA: u32 = 0x1100;
const RESP_OK_DISPLAY_INFO: u32 = 0x1101;
const RESP_OK_EDID: u32 = 0x1104;
const RESP_ERR_UNSPEC: u32 = 0x1200;
const RESP_ERR_INVALID_RESOURCE_ID: u32 = 0x1202;
const RESP_ERR_INVALID_PARAMETER: u32 = 0x1205;

// Pixel formats
const FORMAT_B8G8R8A8_UNORM: u32 = 1;
const FORMAT_B8G8R8X8_UNORM: u32 = 2;
const FORMAT_A8R8G8B8_UNORM: u32 = 3;
const FORMAT_X8R8G8B8_UNORM: u32 = 4;
const FORMAT_R8G8B8A8_UNORM: u32 = 67;
const FORMAT_R8G8B8X8_UNORM: u32 = 134;

const CTRL_HDR_SIZE: usize = 24;
const MAX_TOTAL_GPU_RESOURCE_BYTES: usize = 512 * 1024 * 1024; // 512 MiB cumulative guest 2D budget

/// Events emitted by [`VirtioGpu`] to Crucible's native `display.sock` server.
#[derive(Debug)]
pub enum GpuDisplayEvent {
    /// New shared-`memfd` RGBA8888 scanout buffer (sent once per resolution change).
    ScanoutMemfd {
        fd: OwnedFd,
        width: u32,
        height: u32,
        stride: u32,
    },
    /// Dirty rectangle updated in-place inside the active scanout `memfd`.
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

/// Shared `memfd` backing store for zero-copy 2D scanout delivery over `SCM_RIGHTS`.
///
/// Sealed with `F_SEAL_SHRINK | F_SEAL_GROW | F_SEAL_SEAL` and updated via `pwrite`
/// (`FileExt::write_all_at`) so neither producer nor consumer can trigger `SIGBUS` or
/// Rust shared-slice aliasing UB.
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

/// VirtIO 1.2 GPU 2D device wired to Crucible's `FrameSurface` and optional `GpuEventSink`.
pub struct VirtioGpu {
    width: u32,
    height: u32,
    events_read: u32,
    resources: HashMap<u32, GpuResource2D>,
    total_resource_bytes: usize,
    scanout_resource_id: u32,
    scanout_memfd: Option<ScanoutMemfd>,
    cursor_visible: bool,
    surface: Arc<FrameSurface>,
    event_sink: Option<GpuEventSink>,
    pending_resize: Arc<Mutex<Option<(u32, u32)>>>,
    wake_fd: Arc<EventFd>,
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
        let pending_resize = Arc::new(Mutex::new(None));
        let wake_fd = Arc::new(
            EventFd::new(libc::EFD_NONBLOCK).expect("eventfd creation for VirtioGpu must succeed"),
        );
        let handle = VirtioGpuHandle {
            pending_resize: Arc::clone(&pending_resize),
            wake_fd: Arc::clone(&wake_fd),
        };
        let gpu = Self {
            width,
            height,
            events_read: 0,
            resources: HashMap::new(),
            total_resource_bytes: 0,
            scanout_resource_id: 0,
            scanout_memfd: None,
            cursor_visible: false,
            surface,
            event_sink,
            pending_resize,
            wake_fd,
        };
        (gpu, handle)
    }

    pub fn set_event_sink(&mut self, sink: GpuEventSink) {
        self.event_sink = Some(sink);
    }

    fn emit(&self, ev: GpuDisplayEvent) {
        if let Some(sink) = &self.event_sink {
            sink(ev);
        }
    }

    fn sync_scanout_memfd(
        &mut self,
        res_width: u32,
        res_height: u32,
        pixels: &[u8],
        rect: DamageRect,
    ) {
        let needs_new = self
            .scanout_memfd
            .as_ref()
            .is_none_or(|m| m.width != res_width || m.height != res_height);
        if needs_new {
            if let Some(memfd) = ScanoutMemfd::new(res_width, res_height) {
                let copy_len = memfd.len.min(pixels.len());
                memfd.write_at(0, &pixels[..copy_len]);
                let dup = memfd.duplicate_fd();
                self.scanout_memfd = Some(memfd);
                if let Some(fd) = dup {
                    self.emit(GpuDisplayEvent::ScanoutMemfd {
                        fd,
                        width: res_width,
                        height: res_height,
                        stride: res_width.saturating_mul(4),
                    });
                }
            }
            return;
        }

        if let Some(memfd) = &self.scanout_memfd {
            let stride = (res_width as usize) * 4;
            let copy_h = rect.height.min(res_height.saturating_sub(rect.y)) as usize;
            let copy_w = rect.width.min(res_width.saturating_sub(rect.x)) as usize;
            let row_bytes = copy_w * 4;
            for row in 0..copy_h {
                let off = ((rect.y as usize) + row) * stride + (rect.x as usize) * 4;
                if off + row_bytes <= memfd.len && off + row_bytes <= pixels.len() {
                    memfd.write_at(off, &pixels[off..off + row_bytes]);
                }
            }
            self.emit(GpuDisplayEvent::Damage(rect));
        }
    }

    fn handle_ctrl(&mut self, req: &[u8], mem: &GuestMemory) -> Vec<u8> {
        if req.len() < CTRL_HDR_SIZE {
            return make_hdr(RESP_ERR_INVALID_PARAMETER, 0);
        }
        let cmd_type = read_u32_le(req, 0);
        let flags = read_u32_le(req, 4);
        let fence_id = read_u64_le(req, 8);
        let ctx_id = read_u32_le(req, 16);

        let mut resp = match cmd_type {
            CMD_GET_DISPLAY_INFO => {
                // Header (24 bytes) + 16 * virtio_gpu_display_one (24 bytes each = 384 bytes)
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
                    // Header (24) + size (4) + padding (4) + edid[1024]
                    let mut out = vec![0u8; CTRL_HDR_SIZE + 8 + 1024];
                    out[0..4].copy_from_slice(&RESP_OK_EDID.to_le_bytes());
                    out[CTRL_HDR_SIZE..CTRL_HDR_SIZE + 4].copy_from_slice(&128u32.to_le_bytes());
                    let edid = generate_edid_1_4(self.width, self.height);
                    out[CTRL_HDR_SIZE + 8..CTRL_HDR_SIZE + 8 + 128].copy_from_slice(&edid);
                    out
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
                        return make_hdr(RESP_ERR_INVALID_PARAMETER, 0);
                    };
                    let prev_len = self.resources.get(&res_id).map_or(0, |r| r.pixels.len());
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
                            self.resources.insert(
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
            CMD_RESOURCE_UNREF if req.len() >= CTRL_HDR_SIZE + 4 => {
                let res_id = read_u32_le(req, CTRL_HDR_SIZE);
                if let Some(old) = self.resources.remove(&res_id) {
                    self.total_resource_bytes =
                        self.total_resource_bytes.saturating_sub(old.pixels.len());
                }
                if self.scanout_resource_id == res_id {
                    self.scanout_resource_id = 0;
                    self.emit(GpuDisplayEvent::Disabled);
                }
                make_hdr(RESP_OK_NODATA, 0)
            }
            CMD_SET_SCANOUT if req.len() >= CTRL_HDR_SIZE + 24 => {
                let scanout_id = read_u32_le(req, CTRL_HDR_SIZE + 16);
                let res_id = read_u32_le(req, CTRL_HDR_SIZE + 20);
                if scanout_id == 0 {
                    self.scanout_resource_id = res_id;
                    if res_id == 0 {
                        self.emit(GpuDisplayEvent::Disabled);
                    }
                }
                make_hdr(RESP_OK_NODATA, 0)
            }
            CMD_RESOURCE_ATTACH_BACKING if req.len() >= CTRL_HDR_SIZE + 8 => {
                let res_id = read_u32_le(req, CTRL_HDR_SIZE);
                let nr_entries = read_u32_le(req, CTRL_HDR_SIZE + 4) as usize;
                if let Some(res) = self.resources.get_mut(&res_id) {
                    res.backing.clear();
                    let entries_off = CTRL_HDR_SIZE + 8;
                    for i in 0..nr_entries {
                        let off = entries_off + i * 16;
                        if off + 16 > req.len() {
                            break;
                        }
                        res.backing.push(BackingEntry {
                            addr: read_u64_le(req, off),
                            length: read_u32_le(req, off + 8),
                        });
                    }
                    make_hdr(RESP_OK_NODATA, 0)
                } else {
                    make_hdr(RESP_ERR_INVALID_RESOURCE_ID, 0)
                }
            }
            CMD_RESOURCE_DETACH_BACKING if req.len() >= CTRL_HDR_SIZE + 4 => {
                let res_id = read_u32_le(req, CTRL_HDR_SIZE);
                if let Some(res) = self.resources.get_mut(&res_id) {
                    res.backing.clear();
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
                if let Some(res) = self.resources.get_mut(&res_id) {
                    transfer_to_host_2d(res, rx, ry, rw, rh, offset, mem);
                    make_hdr(RESP_OK_NODATA, 0)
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
                let flush_info = self
                    .resources
                    .get(&res_id)
                    .map(|res| (res.width, res.height, res.pixels.clone()));
                if let Some((rw_full, rh_full, pixels)) = flush_info {
                    if res_id == self.scanout_resource_id {
                        let rect = DamageRect {
                            x: rx,
                            y: ry,
                            width: rw,
                            height: rh,
                        };
                        self.surface
                            .publish_frame(rw_full, rh_full, &pixels, vec![rect]);
                        self.sync_scanout_memfd(rw_full, rh_full, &pixels, rect);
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
                } else if let Some(res) = self.resources.get(&res_id) {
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

        // Echo fence bit + fence_id + ctx_id if VIRTIO_GPU_FLAG_FENCE (bit 0) was set.
        if (flags & 1) != 0 && resp.len() >= CTRL_HDR_SIZE {
            resp[4..8].copy_from_slice(&1u32.to_le_bytes());
            resp[8..16].copy_from_slice(&fence_id.to_le_bytes());
            resp[16..20].copy_from_slice(&ctx_id.to_le_bytes());
        }
        resp
    }
}

impl VirtioDevice for VirtioGpu {
    fn device_id(&self) -> u32 {
        VIRTIO_DEVICE_GPU
    }

    fn features(&self) -> u64 {
        VIRTIO_F_VERSION_1 | VIRTIO_GPU_F_EDID
    }

    fn queue_max_sizes(&self) -> &[u16] {
        &[64, 64]
    }

    fn config_read(&self, offset: u64, data: &mut [u8]) {
        let mut cfg = [0u8; 16];
        cfg[0..4].copy_from_slice(&self.events_read.to_le_bytes());
        // offset 4..8: events_clear (write-only)
        // offset 8..12: num_scanouts = 1
        cfg[8..12].copy_from_slice(&1u32.to_le_bytes());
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
        self.resources.clear();
        self.total_resource_bytes = 0;
        self.scanout_resource_id = 0;
        self.scanout_memfd = None;
        self.events_read = 0;
        self.cursor_visible = false;
    }

    fn host_wake_fd(&self) -> Option<RawFd> {
        Some(self.wake_fd.as_raw_fd())
    }

    fn poll_host_events(
        &mut self,
        _queues: &mut [VirtQueue],
        _mem: &GuestMemory,
    ) -> Result<HostEventWake> {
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
            return Ok(HostEventWake {
                queue_irqs: 0,
                config_changed: true,
            });
        }
        Ok(HostEventWake::default())
    }

    fn process_queue(
        &mut self,
        _queue_idx: usize,
        queue: &mut VirtQueue,
        mem: &GuestMemory,
    ) -> Result<bool> {
        let mut notified = false;
        while let Some((head, chain)) = queue.pop_avail(mem)? {
            let mut req_buf = Vec::new();
            let mut resp_descs = Vec::new();

            for desc in chain {
                if (desc.flags & VIRTQ_DESC_F_WRITE) != 0 {
                    resp_descs.push(desc);
                } else if desc.len > 0 {
                    let mut chunk = vec![0u8; desc.len as usize];
                    if mem.read_slice(desc.addr, &mut chunk).is_ok() {
                        req_buf.extend_from_slice(&chunk);
                    }
                }
            }

            let resp = self.handle_ctrl(&req_buf, mem);
            let mut written = 0usize;
            for desc in resp_descs {
                if written >= resp.len() {
                    break;
                }
                let n = (desc.len as usize).min(resp.len() - written);
                if mem
                    .write_slice(desc.addr, &resp[written..written + n])
                    .is_ok()
                {
                    written += n;
                }
            }

            queue.push_used(mem, head, written as u32)?;
            notified = true;
        }
        Ok(notified)
    }
}

/// Generates a standards-compliant 128-byte EDID 1.4 block for `(width, height)` at 60 Hz.
pub fn generate_edid_1_4(width: u32, height: u32) -> [u8; 128] {
    let w = width.clamp(64, 4095);
    let h = height.clamp(64, 4095);
    let mut edid = [0u8; 128];

    // Fixed EDID header
    edid[0..8].copy_from_slice(&[0x00, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0x00]);
    // Manufacturer ID "CRC" (C=3, R=18, C=3 -> 0x0e43 big-endian)
    edid[8] = 0x0e;
    edid[9] = 0x43;
    // Product code = 0x0001
    edid[10] = 0x01;
    edid[11] = 0x00;
    // Manufacture week/year (week 1, 2026 -> 36)
    edid[16] = 1;
    edid[17] = 36;
    // EDID 1.4
    edid[18] = 1;
    edid[19] = 4;
    // Digital input, 8-bit color depth, DisplayPort-like
    edid[20] = 0xa5;
    // Screen size in cm (~96 DPI)
    edid[21] = ((w * 254) / 9600).clamp(1, 255) as u8;
    edid[22] = ((h * 254) / 9600).clamp(1, 255) as u8;
    // Gamma 2.2 ((2.2 * 100) - 100 = 120)
    edid[23] = 120;
    // Feature support: sRGB + preferred timing mode in DTD 1
    edid[24] = 0x06;
    // Standard sRGB chromaticity coordinates
    edid[25..35].copy_from_slice(&[0xee, 0x91, 0xa3, 0x54, 0x4c, 0x99, 0x26, 0x0f, 0x50, 0x54]);

    // Descriptor 1 (offset 54): Preferred Detailed Timing Descriptor (60 Hz)
    let hblank: u32 = 160;
    let vblank: u32 = 45;
    let htotal = w + hblank;
    let vtotal = h + vblank;
    // Pixel clock in 10 kHz units = (htotal * vtotal * 60) / 10_000
    let pclk_10khz = ((u64::from(htotal) * u64::from(vtotal) * 60) / 10_000).clamp(1, 65535) as u16;
    let d1 = 54;
    edid[d1..d1 + 2].copy_from_slice(&pclk_10khz.to_le_bytes());
    edid[d1 + 2] = (w & 0xff) as u8;
    edid[d1 + 3] = (hblank & 0xff) as u8;
    edid[d1 + 4] = (((w >> 8) & 0x0f) << 4 | ((hblank >> 8) & 0x0f)) as u8;
    edid[d1 + 5] = (h & 0xff) as u8;
    edid[d1 + 6] = (vblank & 0xff) as u8;
    edid[d1 + 7] = (((h >> 8) & 0x0f) << 4 | ((vblank >> 8) & 0x0f)) as u8;
    edid[d1 + 8] = 48; // H front porch
    edid[d1 + 9] = 32; // H sync pulse width
    edid[d1 + 10] = (3 << 4) | 6; // V front porch = 3, V sync = 6
    edid[d1 + 11] = 0;
    let w_mm = ((w * 254) / 960).min(4095);
    let h_mm = ((h * 254) / 960).min(4095);
    edid[d1 + 12] = (w_mm & 0xff) as u8;
    edid[d1 + 13] = (h_mm & 0xff) as u8;
    edid[d1 + 14] = (((w_mm >> 8) & 0x0f) << 4 | ((h_mm >> 8) & 0x0f)) as u8;
    edid[d1 + 17] = 0x1e; // Digital separate sync, +H/+V

    // Descriptor 2 (offset 72): Monitor Name ("Crucible\n    ")
    let d2 = 72;
    edid[d2 + 3] = 0xfc;
    edid[d2 + 5..d2 + 18].copy_from_slice(b"Crucible\n    ");

    // Descriptor 3 (offset 90): Display Range Limits
    let d3 = 90;
    edid[d3 + 3] = 0xfd;
    edid[d3 + 5] = 30; // min V rate Hz
    edid[d3 + 6] = 144; // max V rate Hz
    edid[d3 + 7] = 15; // min H rate kHz
    edid[d3 + 8] = 255; // max H rate kHz
    edid[d3 + 9] = 60; // max pixel clock = 600 MHz
    edid[d3 + 10] = 0x01; // range limits only

    // Descriptor 4 (offset 108): Dummy descriptor
    edid[108 + 3] = 0x10;

    // Checksum: sum of all 128 bytes == 0 mod 256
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
    mem: &GuestMemory,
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
    mem: &GuestMemory,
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
}

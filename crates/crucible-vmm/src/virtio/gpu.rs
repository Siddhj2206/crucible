//! Modern VirtIO 1.1+ GPU 2D device (`virtio-gpu`, device ID 16).
//!
//! Implements the VirtIO GPU 2D command set required by both OVMF's `VirtioGpuDxe`
//! (UEFI Graphics Output Protocol) and Linux's `virtio-gpu` KMS driver, publishing
//! every `RESOURCE_FLUSH` dirty rectangle directly into Crucible's `cua::FrameSurface`.

use std::collections::HashMap;
use std::sync::Arc;

use crate::cua::{DamageRect, FrameSurface};
use crate::error::Result;
use crate::memory::GuestMemory;
use crate::virtio::{
    VIRTIO_DEVICE_GPU, VIRTIO_F_VERSION_1, VIRTQ_DESC_F_WRITE, VirtQueue, VirtioDevice,
};

// VirtIO GPU 2D commands
const CMD_GET_DISPLAY_INFO: u32 = 0x0100;
const CMD_RESOURCE_CREATE_2D: u32 = 0x0101;
const CMD_RESOURCE_UNREF: u32 = 0x0102;
const CMD_SET_SCANOUT: u32 = 0x0103;
const CMD_RESOURCE_FLUSH: u32 = 0x0104;
const CMD_TRANSFER_TO_HOST_2D: u32 = 0x0105;
const CMD_RESOURCE_ATTACH_BACKING: u32 = 0x0106;
const CMD_RESOURCE_DETACH_BACKING: u32 = 0x0107;
const CMD_UPDATE_CURSOR: u32 = 0x0300;
const CMD_MOVE_CURSOR: u32 = 0x0301;

// VirtIO GPU responses
const RESP_OK_NODATA: u32 = 0x1100;
const RESP_OK_DISPLAY_INFO: u32 = 0x1101;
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

/// VirtIO 1.1+ GPU 2D device wired directly to Crucible's `FrameSurface`.
pub struct VirtioGpu {
    width: u32,
    height: u32,
    resources: HashMap<u32, GpuResource2D>,
    scanout_resource_id: u32,
    surface: Arc<FrameSurface>,
}

impl VirtioGpu {
    pub fn new(width: u32, height: u32, surface: Arc<FrameSurface>) -> Self {
        Self {
            width,
            height,
            resources: HashMap::new(),
            scanout_resource_id: 0,
            surface,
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
                // Scanout 0: rect { x=0, y=0, width, height }, enabled=1, flags=0
                let s0 = CTRL_HDR_SIZE;
                out[s0 + 8..s0 + 12].copy_from_slice(&self.width.to_le_bytes());
                out[s0 + 12..s0 + 16].copy_from_slice(&self.height.to_le_bytes());
                out[s0 + 16..s0 + 20].copy_from_slice(&1u32.to_le_bytes());
                out
            }
            CMD_RESOURCE_CREATE_2D if req.len() >= CTRL_HDR_SIZE + 16 => {
                let res_id = read_u32_le(req, CTRL_HDR_SIZE);
                let format = read_u32_le(req, CTRL_HDR_SIZE + 4);
                let width = read_u32_le(req, CTRL_HDR_SIZE + 8);
                let height = read_u32_le(req, CTRL_HDR_SIZE + 12);
                if res_id == 0 || width == 0 || height == 0 || width > 8192 || height > 8192 {
                    make_hdr(RESP_ERR_INVALID_PARAMETER, 0)
                } else {
                    let byte_len = (width as usize)
                        .saturating_mul(height as usize)
                        .saturating_mul(4);
                    self.resources.insert(
                        res_id,
                        GpuResource2D {
                            width,
                            height,
                            format,
                            pixels: vec![0u8; byte_len],
                            backing: Vec::new(),
                        },
                    );
                    make_hdr(RESP_OK_NODATA, 0)
                }
            }
            CMD_RESOURCE_UNREF if req.len() >= CTRL_HDR_SIZE + 4 => {
                let res_id = read_u32_le(req, CTRL_HDR_SIZE);
                self.resources.remove(&res_id);
                if self.scanout_resource_id == res_id {
                    self.scanout_resource_id = 0;
                }
                make_hdr(RESP_OK_NODATA, 0)
            }
            CMD_SET_SCANOUT if req.len() >= CTRL_HDR_SIZE + 24 => {
                let scanout_id = read_u32_le(req, CTRL_HDR_SIZE + 16);
                let res_id = read_u32_le(req, CTRL_HDR_SIZE + 20);
                if scanout_id == 0 {
                    self.scanout_resource_id = res_id;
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
                if let Some(res) = self.resources.get(&res_id) {
                    if res_id == self.scanout_resource_id {
                        self.surface.publish_frame(
                            res.width,
                            res.height,
                            &res.pixels,
                            vec![DamageRect {
                                x: rx,
                                y: ry,
                                width: rw,
                                height: rh,
                            }],
                        );
                    }
                    make_hdr(RESP_OK_NODATA, 0)
                } else {
                    make_hdr(RESP_ERR_INVALID_RESOURCE_ID, 0)
                }
            }
            CMD_UPDATE_CURSOR | CMD_MOVE_CURSOR => make_hdr(RESP_OK_NODATA, 0),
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
        VIRTIO_F_VERSION_1
    }

    fn queue_max_sizes(&self) -> &[u16] {
        &[64, 64]
    }

    fn config_read(&self, offset: u64, data: &mut [u8]) {
        let mut cfg = [0u8; 16];
        // num_scanouts = 1 at offset 8
        cfg[8..12].copy_from_slice(&1u32.to_le_bytes());
        let off = offset as usize;
        for (i, dst) in data.iter_mut().enumerate() {
            *dst = cfg.get(off + i).copied().unwrap_or(0);
        }
    }

    fn reset(&mut self) {
        self.resources.clear();
        self.scanout_resource_id = 0;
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

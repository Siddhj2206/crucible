//! Modern VirtIO 1.1+ PCIe transport with MSI-X (`KVM_SIGNAL_MSI`) and INTx fallback.
//!
//! Layout inside 64 KiB 64-bit MMIO BAR4:
//! - `0x0000..0x1000`: Common Configuration (`VIRTIO_PCI_CAP_COMMON_CFG`)
//! - `0x1000..0x2000`: Queue Notify (`VIRTIO_PCI_CAP_NOTIFY_CFG`, multiplier = 4)
//! - `0x2000..0x3000`: ISR Status (`VIRTIO_PCI_CAP_ISR_CFG`)
//! - `0x3000..0x4000`: Device-Specific Configuration (`VIRTIO_PCI_CAP_DEVICE_CFG`)
//! - `0x4000..0x5000`: MSI-X Vector Table (16 vectors × 16 bytes)
//! - `0x5000..0x6000`: MSI-X Pending Bit Array

use crate::error::Result;
use crate::memory::GuestMemory;
use crate::pci::{PciFunction, PciInterrupt};
use crate::virtio::{VirtQueue, VirtioDevice};

pub const VIRTIO_PCI_BAR_INDEX: usize = 4;
pub const VIRTIO_PCI_BAR_SIZE: u64 = 0x10000; // 64 KiB

const COMMON_CFG_OFFSET: u32 = 0x0000;
const COMMON_CFG_LEN: u32 = 0x1000;
const NOTIFY_CFG_OFFSET: u32 = 0x1000;
const NOTIFY_CFG_LEN: u32 = 0x1000;
const NOTIFY_OFF_MULTIPLIER: u32 = 4;
const ISR_CFG_OFFSET: u32 = 0x2000;
const ISR_CFG_LEN: u32 = 0x1000;
const DEVICE_CFG_OFFSET: u32 = 0x3000;
const DEVICE_CFG_LEN: u32 = 0x1000;
const MSIX_TABLE_OFFSET: u32 = 0x4000;
const MSIX_PBA_OFFSET: u32 = 0x5000;
const MSIX_MAX_VECTORS: usize = 16;

const VIRTIO_PCI_CAP_COMMON_CFG: u8 = 1;
const VIRTIO_PCI_CAP_NOTIFY_CFG: u8 = 2;
const VIRTIO_PCI_CAP_ISR_CFG: u8 = 3;
const VIRTIO_PCI_CAP_DEVICE_CFG: u8 = 4;

const VIRTIO_MSI_NO_VECTOR: u16 = 0xffff;

#[derive(Debug, Default, Clone, Copy)]
struct MsixEntry {
    msg_addr_lo: u32,
    msg_addr_hi: u32,
    msg_data: u32,
    vector_ctrl: u32, // bit 0 = masked (starts masked per PCIe spec)
}

/// Modern VirtIO 1.1+ PCIe transport wrapping any `VirtioDevice`.
pub struct VirtioPciTransport {
    pub slot: u8,
    pub irq: u32,
    pub msix_cap_offset: u8,
    device: Box<dyn VirtioDevice>,
    queues: Vec<VirtQueue>,
    queue_msix_vectors: Vec<u16>,
    msix_config_vector: u16,
    device_feature_select: u32,
    driver_feature_select: u32,
    driver_features: u64,
    queue_select: u16,
    device_status: u8,
    config_generation: u8,
    isr_status: u8,
    msix_table: [MsixEntry; MSIX_MAX_VECTORS],
    msix_pba: u64,
}

impl VirtioPciTransport {
    /// Creates a `VirtioPciTransport` and populates the corresponding `PciFunction`
    /// with VirtIO 1.1+ capabilities, MSI-X capability, and 64-bit BAR4.
    pub fn new(
        slot: u8,
        bar_base: u64,
        irq: u32,
        class: u8,
        subclass: u8,
        device: Box<dyn VirtioDevice>,
    ) -> (PciFunction, Self) {
        let virtio_id = device.device_id() as u16;
        let mut func = PciFunction::new(0, slot, 0, 0x1af4, 0x1040 + virtio_id);
        // Revision 1 = VirtIO 1.0+ non-transitional modern device
        func.set_class(class, subclass, 0x00, 0x01);
        func.set_subsystem(0x1af4, 0x0040 + virtio_id);
        func.set_interrupt(irq as u8, 1); // INTA#
        func.set_bar64(VIRTIO_PCI_BAR_INDEX, bar_base, VIRTIO_PCI_BAR_SIZE);

        // 1. MSI-X capability (cap_id = 0x11, 12 bytes)
        let table_size_minus_1 = (MSIX_MAX_VECTORS as u16) - 1;
        let mut msix_cap = [0u8; 12];
        msix_cap[0] = 0x11;
        msix_cap[2..4].copy_from_slice(&table_size_minus_1.to_le_bytes());
        let table_bir = MSIX_TABLE_OFFSET | (VIRTIO_PCI_BAR_INDEX as u32);
        let pba_bir = MSIX_PBA_OFFSET | (VIRTIO_PCI_BAR_INDEX as u32);
        msix_cap[4..8].copy_from_slice(&table_bir.to_le_bytes());
        msix_cap[8..12].copy_from_slice(&pba_bir.to_le_bytes());
        let msix_cap_offset = func.add_capability(&msix_cap);

        // 2. VirtIO PCI capabilities (cap_id = 0x09)
        func.add_capability(&build_virtio_cap(
            VIRTIO_PCI_CAP_COMMON_CFG,
            VIRTIO_PCI_BAR_INDEX as u8,
            COMMON_CFG_OFFSET,
            COMMON_CFG_LEN,
        ));

        let mut notify_cap = [0u8; 20];
        notify_cap[..16].copy_from_slice(&build_virtio_cap(
            VIRTIO_PCI_CAP_NOTIFY_CFG,
            VIRTIO_PCI_BAR_INDEX as u8,
            NOTIFY_CFG_OFFSET,
            NOTIFY_CFG_LEN,
        ));
        notify_cap[2] = 20; // cap_len = 20
        notify_cap[16..20].copy_from_slice(&NOTIFY_OFF_MULTIPLIER.to_le_bytes());
        func.add_capability(&notify_cap);

        func.add_capability(&build_virtio_cap(
            VIRTIO_PCI_CAP_ISR_CFG,
            VIRTIO_PCI_BAR_INDEX as u8,
            ISR_CFG_OFFSET,
            ISR_CFG_LEN,
        ));

        func.add_capability(&build_virtio_cap(
            VIRTIO_PCI_CAP_DEVICE_CFG,
            VIRTIO_PCI_BAR_INDEX as u8,
            DEVICE_CFG_OFFSET,
            DEVICE_CFG_LEN,
        ));

        let queues: Vec<VirtQueue> = device
            .queue_max_sizes()
            .iter()
            .map(|&max| VirtQueue::new(max))
            .collect();
        let queue_msix_vectors = vec![VIRTIO_MSI_NO_VECTOR; queues.len()];
        let mut msix_table = [MsixEntry::default(); MSIX_MAX_VECTORS];
        for entry in &mut msix_table {
            entry.vector_ctrl = 1; // Masked by default
        }

        let transport = Self {
            slot,
            irq,
            msix_cap_offset,
            device,
            queues,
            queue_msix_vectors,
            msix_config_vector: VIRTIO_MSI_NO_VECTOR,
            device_feature_select: 0,
            driver_feature_select: 0,
            driver_features: 0,
            queue_select: 0,
            device_status: 0,
            config_generation: 0,
            isr_status: 0,
            msix_table,
            msix_pba: 0,
        };

        (func, transport)
    }

    pub fn bar_read(&mut self, offset: u64, data: &mut [u8]) {
        if offset < u64::from(COMMON_CFG_OFFSET + COMMON_CFG_LEN) {
            self.read_common_cfg(offset, data);
        } else if (u64::from(ISR_CFG_OFFSET)..u64::from(ISR_CFG_OFFSET + ISR_CFG_LEN))
            .contains(&offset)
        {
            if let Some(first) = data.first_mut() {
                *first = self.isr_status;
                self.isr_status = 0; // Read-to-clear
            }
            for b in data.iter_mut().skip(1) {
                *b = 0;
            }
        } else if (u64::from(DEVICE_CFG_OFFSET)..u64::from(DEVICE_CFG_OFFSET + DEVICE_CFG_LEN))
            .contains(&offset)
        {
            self.device
                .config_read(offset - u64::from(DEVICE_CFG_OFFSET), data);
        } else if (u64::from(MSIX_TABLE_OFFSET)..u64::from(MSIX_TABLE_OFFSET + 0x1000))
            .contains(&offset)
        {
            self.read_msix_table(offset - u64::from(MSIX_TABLE_OFFSET), data);
        } else if (u64::from(MSIX_PBA_OFFSET)..u64::from(MSIX_PBA_OFFSET + 0x1000))
            .contains(&offset)
        {
            let bytes = self.msix_pba.to_le_bytes();
            let rel = (offset - u64::from(MSIX_PBA_OFFSET)) as usize;
            for (i, dst) in data.iter_mut().enumerate() {
                *dst = bytes.get(rel + i).copied().unwrap_or(0);
            }
        } else {
            data.fill(0);
        }
    }

    pub fn bar_write(
        &mut self,
        offset: u64,
        data: &[u8],
        mem: &GuestMemory,
        msix_enabled: bool,
        msix_func_masked: bool,
    ) -> Result<Option<PciInterrupt>> {
        if offset < u64::from(COMMON_CFG_OFFSET + COMMON_CFG_LEN) {
            self.write_common_cfg(offset, data);
            return Ok(None);
        }
        if (u64::from(NOTIFY_CFG_OFFSET)..u64::from(NOTIFY_CFG_OFFSET + NOTIFY_CFG_LEN))
            .contains(&offset)
        {
            let rel = offset - u64::from(NOTIFY_CFG_OFFSET);
            let qidx = if data.len() >= 2 {
                let val = u16::from_le_bytes([data[0], data[1]]) as usize;
                if val < self.queues.len() {
                    val
                } else {
                    (rel / u64::from(NOTIFY_OFF_MULTIPLIER)) as usize
                }
            } else {
                (rel / u64::from(NOTIFY_OFF_MULTIPLIER)) as usize
            };

            if let Some(q) = self.queues.get_mut(qidx)
                && self.device.process_queue(qidx, q, mem)?
            {
                return Ok(self.signal_queue_irq(qidx, msix_enabled, msix_func_masked));
            }
            return Ok(None);
        }
        if (u64::from(DEVICE_CFG_OFFSET)..u64::from(DEVICE_CFG_OFFSET + DEVICE_CFG_LEN))
            .contains(&offset)
        {
            self.device
                .config_write(offset - u64::from(DEVICE_CFG_OFFSET), data);
            return Ok(None);
        }
        if (u64::from(MSIX_TABLE_OFFSET)..u64::from(MSIX_TABLE_OFFSET + 0x1000)).contains(&offset) {
            self.write_msix_table(offset - u64::from(MSIX_TABLE_OFFSET), data);
        }
        Ok(None)
    }

    fn signal_queue_irq(
        &mut self,
        qidx: usize,
        msix_enabled: bool,
        msix_func_masked: bool,
    ) -> Option<PciInterrupt> {
        if msix_enabled {
            let vec = self
                .queue_msix_vectors
                .get(qidx)
                .copied()
                .unwrap_or(VIRTIO_MSI_NO_VECTOR);
            if vec != VIRTIO_MSI_NO_VECTOR && usize::from(vec) < MSIX_MAX_VECTORS {
                let entry = self.msix_table[usize::from(vec)];
                if msix_func_masked || (entry.vector_ctrl & 1) != 0 {
                    self.msix_pba |= 1u64 << vec;
                    return None;
                }
                let addr = (u64::from(entry.msg_addr_hi) << 32) | u64::from(entry.msg_addr_lo);
                if addr != 0 {
                    return Some(PciInterrupt::Msi {
                        addr,
                        data: entry.msg_data,
                    });
                }
            }
            return None;
        }
        self.isr_status |= 0x01;
        Some(PciInterrupt::Intx(self.irq))
    }

    fn read_common_cfg(&self, offset: u64, data: &mut [u8]) {
        let qidx = usize::from(self.queue_select);
        let q = self.queues.get(qidx);
        let val_u64: u64 = match offset {
            0x00 => u64::from(self.device_feature_select),
            0x04 => {
                let f = self.device.features();
                if self.device_feature_select == 0 {
                    f & 0xffff_ffff
                } else {
                    f >> 32
                }
            }
            0x08 => u64::from(self.driver_feature_select),
            0x0c => {
                if self.driver_feature_select == 0 {
                    self.driver_features & 0xffff_ffff
                } else {
                    self.driver_features >> 32
                }
            }
            0x10 => u64::from(self.msix_config_vector),
            0x12 => self.queues.len() as u64,
            0x14 => u64::from(self.device_status),
            0x15 => u64::from(self.config_generation),
            0x16 => u64::from(self.queue_select),
            0x18 => q.map_or(0, |q| u64::from(q.size)),
            0x1a => self
                .queue_msix_vectors
                .get(qidx)
                .copied()
                .map_or(u64::from(VIRTIO_MSI_NO_VECTOR), u64::from),
            0x1c => q.map_or(0, |q| u64::from(q.ready)),
            0x1e => u64::from(self.queue_select), // queue_notify_off
            0x20 => q.map_or(0, |q| q.desc_addr),
            0x24 => q.map_or(0, |q| q.desc_addr >> 32),
            0x28 => q.map_or(0, |q| q.avail_addr),
            0x2c => q.map_or(0, |q| q.avail_addr >> 32),
            0x30 => q.map_or(0, |q| q.used_addr),
            0x34 => q.map_or(0, |q| q.used_addr >> 32),
            _ => 0,
        };
        let bytes = val_u64.to_le_bytes();
        let n = data.len().min(8);
        data[..n].copy_from_slice(&bytes[..n]);
    }

    fn write_common_cfg(&mut self, offset: u64, data: &[u8]) {
        let mut buf = [0u8; 8];
        let n = data.len().min(8);
        buf[..n].copy_from_slice(&data[..n]);
        let val = u64::from_le_bytes(buf);
        let qidx = usize::from(self.queue_select);

        match offset {
            0x00 => self.device_feature_select = val as u32,
            0x08 => self.driver_feature_select = val as u32,
            0x0c => {
                if self.driver_feature_select == 0 {
                    self.driver_features =
                        (self.driver_features & 0xffff_ffff_0000_0000) | (val & 0xffff_ffff);
                } else {
                    self.driver_features = (self.driver_features & 0x0000_0000_ffff_ffff)
                        | ((val & 0xffff_ffff) << 32);
                }
            }
            0x10 => self.msix_config_vector = val as u16,
            0x14 => {
                self.device_status = val as u8;
                if self.device_status == 0 {
                    self.isr_status = 0;
                    self.msix_config_vector = VIRTIO_MSI_NO_VECTOR;
                    for q in &mut self.queues {
                        q.ready = false;
                        q.size = q.max_size;
                        q.next_avail = 0;
                        q.next_used = 0;
                    }
                    self.queue_msix_vectors.fill(VIRTIO_MSI_NO_VECTOR);
                    self.device.reset();
                }
            }
            0x16 => self.queue_select = val as u16,
            0x18 => {
                if let Some(q) = self.queues.get_mut(qidx) {
                    q.size = (val as u16).min(q.max_size);
                }
            }
            0x1a => {
                if let Some(v) = self.queue_msix_vectors.get_mut(qidx) {
                    *v = val as u16;
                }
            }
            0x1c => {
                if let Some(q) = self.queues.get_mut(qidx) {
                    q.ready = (val as u16) != 0;
                }
            }
            0x20 => {
                if let Some(q) = self.queues.get_mut(qidx) {
                    if data.len() == 8 {
                        q.desc_addr = val;
                    } else {
                        q.desc_addr = (q.desc_addr & 0xffff_ffff_0000_0000) | (val & 0xffff_ffff);
                    }
                }
            }
            0x24 => {
                if let Some(q) = self.queues.get_mut(qidx) {
                    q.desc_addr =
                        (q.desc_addr & 0x0000_0000_ffff_ffff) | ((val & 0xffff_ffff) << 32);
                }
            }
            0x28 => {
                if let Some(q) = self.queues.get_mut(qidx) {
                    if data.len() == 8 {
                        q.avail_addr = val;
                    } else {
                        q.avail_addr = (q.avail_addr & 0xffff_ffff_0000_0000) | (val & 0xffff_ffff);
                    }
                }
            }
            0x2c => {
                if let Some(q) = self.queues.get_mut(qidx) {
                    q.avail_addr =
                        (q.avail_addr & 0x0000_0000_ffff_ffff) | ((val & 0xffff_ffff) << 32);
                }
            }
            0x30 => {
                if let Some(q) = self.queues.get_mut(qidx) {
                    if data.len() == 8 {
                        q.used_addr = val;
                    } else {
                        q.used_addr = (q.used_addr & 0xffff_ffff_0000_0000) | (val & 0xffff_ffff);
                    }
                }
            }
            0x34 => {
                if let Some(q) = self.queues.get_mut(qidx) {
                    q.used_addr =
                        (q.used_addr & 0x0000_0000_ffff_ffff) | ((val & 0xffff_ffff) << 32);
                }
            }
            _ => {}
        }
    }

    fn read_msix_table(&self, offset: u64, data: &mut [u8]) {
        let idx = (offset / 16) as usize;
        let field = (offset % 16) as usize;
        let Some(entry) = self.msix_table.get(idx) else {
            data.fill(0);
            return;
        };
        let mut raw = [0u8; 16];
        raw[0..4].copy_from_slice(&entry.msg_addr_lo.to_le_bytes());
        raw[4..8].copy_from_slice(&entry.msg_addr_hi.to_le_bytes());
        raw[8..12].copy_from_slice(&entry.msg_data.to_le_bytes());
        raw[12..16].copy_from_slice(&entry.vector_ctrl.to_le_bytes());
        for (i, dst) in data.iter_mut().enumerate() {
            *dst = raw.get(field + i).copied().unwrap_or(0);
        }
    }

    fn write_msix_table(&mut self, offset: u64, data: &[u8]) {
        let idx = (offset / 16) as usize;
        let field = (offset % 16) as usize;
        let Some(entry) = self.msix_table.get_mut(idx) else {
            return;
        };
        let mut raw = [0u8; 16];
        raw[0..4].copy_from_slice(&entry.msg_addr_lo.to_le_bytes());
        raw[4..8].copy_from_slice(&entry.msg_addr_hi.to_le_bytes());
        raw[8..12].copy_from_slice(&entry.msg_data.to_le_bytes());
        raw[12..16].copy_from_slice(&entry.vector_ctrl.to_le_bytes());
        for (i, &b) in data.iter().enumerate() {
            if let Some(dst) = raw.get_mut(field + i) {
                *dst = b;
            }
        }
        entry.msg_addr_lo = u32::from_le_bytes([raw[0], raw[1], raw[2], raw[3]]);
        entry.msg_addr_hi = u32::from_le_bytes([raw[4], raw[5], raw[6], raw[7]]);
        entry.msg_data = u32::from_le_bytes([raw[8], raw[9], raw[10], raw[11]]);
        entry.vector_ctrl = u32::from_le_bytes([raw[12], raw[13], raw[14], raw[15]]);
    }
}

fn build_virtio_cap(cfg_type: u8, bar: u8, offset: u32, length: u32) -> [u8; 16] {
    let mut cap = [0u8; 16];
    cap[0] = 0x09; // Vendor-specific capability
    cap[2] = 16; // cap_len
    cap[3] = cfg_type;
    cap[4] = bar;
    cap[8..12].copy_from_slice(&offset.to_le_bytes());
    cap[12..16].copy_from_slice(&length.to_le_bytes());
    cap
}

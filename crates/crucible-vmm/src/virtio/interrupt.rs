//! Shared VirtIO PCI interrupt controller (MSI-X + level-triggered INTx).
//!
//! Single source of truth for both local `VirtioDevice` and `vhost` PCIe endpoints:
//! - MSI-X vector table (16 vectors), per-vector & function masking, and Pending Bit Array (PBA).
//! - Atomic KVM `irqfd` allocation, route updates, and cleanup on reset / drop.
//! - Reference-counted level-triggered PCI INTx assertion/deassertion (`isr_status`).

use std::sync::Arc;

use vmm_sys_util::eventfd::EventFd;

use crate::kvm::IrqRouter;

pub(crate) const MSIX_MAX_VECTORS: usize = 16;
pub(crate) const VIRTIO_MSI_NO_VECTOR: u16 = 0xffff;

#[derive(Debug, Default, Clone, Copy)]
pub(crate) struct MsixEntry {
    pub(crate) msg_addr_lo: u32,
    pub(crate) msg_addr_hi: u32,
    pub(crate) msg_data: u32,
    pub(crate) vector_ctrl: u32, // bit 0 = masked (1 at reset per PCIe spec)
}

impl MsixEntry {
    fn addr(self) -> u64 {
        (u64::from(self.msg_addr_hi) << 32) | u64::from(self.msg_addr_lo)
    }

    fn is_masked(self) -> bool {
        (self.vector_ctrl & 1) != 0
    }

    fn to_bytes(self) -> [u8; 16] {
        let mut raw = [0u8; 16];
        raw[0..4].copy_from_slice(&self.msg_addr_lo.to_le_bytes());
        raw[4..8].copy_from_slice(&self.msg_addr_hi.to_le_bytes());
        raw[8..12].copy_from_slice(&self.msg_data.to_le_bytes());
        raw[12..16].copy_from_slice(&self.vector_ctrl.to_le_bytes());
        raw
    }

    fn from_bytes(raw: [u8; 16]) -> Self {
        Self {
            msg_addr_lo: u32::from_le_bytes([raw[0], raw[1], raw[2], raw[3]]),
            msg_addr_hi: u32::from_le_bytes([raw[4], raw[5], raw[6], raw[7]]),
            msg_data: u32::from_le_bytes([raw[8], raw[9], raw[10], raw[11]]),
            vector_ctrl: u32::from_le_bytes([raw[12], raw[13], raw[14], raw[15]]),
        }
    }
}

struct MsixBinding {
    gsi: u32,
    irqfd: EventFd,
}

#[derive(Debug, Clone)]
pub(crate) struct InterruptSnapshot {
    isr_status: u8,
    intx_asserted: bool,
    msix_enabled: bool,
    msix_func_masked: bool,
    msix_config_vector: u16,
    queue_msix_vectors: Vec<u16>,
    msix_table: [MsixEntry; MSIX_MAX_VECTORS],
    msix_pba: u64,
}

pub(crate) struct InterruptController {
    irq: u32,
    isr_status: u8,
    intx_asserted: bool,
    msix_enabled: bool,
    msix_func_masked: bool,
    pub(crate) msix_config_vector: u16,
    pub(crate) queue_msix_vectors: Vec<u16>,
    msix_table: [MsixEntry; MSIX_MAX_VECTORS],
    msix_bindings: [Option<MsixBinding>; MSIX_MAX_VECTORS],
    msix_pba: u64,
    irqs: Option<Arc<IrqRouter>>,
}

impl Drop for InterruptController {
    fn drop(&mut self) {
        self.deassert_intx();
        self.release_all_bindings();
    }
}

impl InterruptController {
    pub(crate) fn new(irq: u32, num_queues: usize) -> Self {
        let mut msix_table = [MsixEntry::default(); MSIX_MAX_VECTORS];
        for entry in &mut msix_table {
            entry.vector_ctrl = 1; // masked per PCIe spec
        }
        Self {
            irq,
            isr_status: 0,
            intx_asserted: false,
            msix_enabled: false,
            msix_func_masked: false,
            msix_config_vector: VIRTIO_MSI_NO_VECTOR,
            queue_msix_vectors: vec![VIRTIO_MSI_NO_VECTOR; num_queues],
            msix_table,
            msix_bindings: std::array::from_fn(|_| None),
            msix_pba: 0,
            irqs: None,
        }
    }

    pub(crate) fn attach_router(&mut self, irqs: &Arc<IrqRouter>) {
        if self.irqs.is_none() {
            self.irqs = Some(Arc::clone(irqs));
        }
    }

    pub(crate) fn reset(&mut self) {
        self.isr_status = 0;
        self.deassert_intx();
        self.msix_pba = 0;
        self.msix_config_vector = VIRTIO_MSI_NO_VECTOR;
        self.queue_msix_vectors.fill(VIRTIO_MSI_NO_VECTOR);
        self.release_all_bindings();
    }

    pub(crate) fn snapshot(&self) -> InterruptSnapshot {
        InterruptSnapshot {
            isr_status: self.isr_status,
            intx_asserted: self.intx_asserted,
            msix_enabled: self.msix_enabled,
            msix_func_masked: self.msix_func_masked,
            msix_config_vector: self.msix_config_vector,
            queue_msix_vectors: self.queue_msix_vectors.clone(),
            msix_table: self.msix_table,
            msix_pba: self.msix_pba,
        }
    }

    pub(crate) fn restore(&mut self, snap: &InterruptSnapshot) {
        self.deassert_intx();
        self.release_all_bindings();
        self.isr_status = snap.isr_status;
        self.msix_enabled = snap.msix_enabled;
        self.msix_func_masked = snap.msix_func_masked;
        self.msix_config_vector = snap.msix_config_vector;
        self.queue_msix_vectors = snap.queue_msix_vectors.clone();
        self.msix_table = snap.msix_table;
        self.msix_pba = snap.msix_pba;
        for idx in 0..MSIX_MAX_VECTORS {
            self.sync_binding(idx);
        }
        if snap.intx_asserted && !self.msix_enabled {
            self.assert_intx();
        }
    }

    pub(crate) fn set_msix_control(&mut self, enabled: bool, func_masked: bool) {
        self.msix_enabled = enabled;
        self.msix_func_masked = func_masked;
        if enabled {
            self.deassert_intx();
            if !func_masked {
                for idx in 0..MSIX_MAX_VECTORS {
                    self.replay_pending(idx);
                }
            }
        }
    }

    pub(crate) fn read_isr(&mut self) -> u8 {
        let val = self.isr_status;
        self.isr_status = 0;
        self.deassert_intx();
        val
    }

    pub(crate) fn read_msix_table(&self, offset: u64, data: &mut [u8]) {
        let idx = (offset / 16) as usize;
        let field = (offset % 16) as usize;
        let Some(entry) = self.msix_table.get(idx) else {
            data.fill(0);
            return;
        };
        let raw = entry.to_bytes();
        for (i, dst) in data.iter_mut().enumerate() {
            *dst = raw.get(field + i).copied().unwrap_or(0);
        }
    }

    pub(crate) fn write_msix_table(
        &mut self,
        offset: u64,
        data: &[u8],
        irqs: Option<&Arc<IrqRouter>>,
    ) {
        if let Some(r) = irqs {
            self.attach_router(r);
        }
        let idx = (offset / 16) as usize;
        let field = (offset % 16) as usize;
        let Some(entry) = self.msix_table.get_mut(idx) else {
            return;
        };
        let mut raw = entry.to_bytes();
        for (i, &b) in data.iter().enumerate() {
            if let Some(dst) = raw.get_mut(field + i) {
                *dst = b;
            }
        }
        *entry = MsixEntry::from_bytes(raw);
        self.sync_binding(idx);
        self.replay_pending(idx);
    }

    pub(crate) fn read_pba(&self, offset: u64, data: &mut [u8]) {
        let bytes = self.msix_pba.to_le_bytes();
        let rel = offset as usize;
        for (i, dst) in data.iter_mut().enumerate() {
            *dst = bytes.get(rel + i).copied().unwrap_or(0);
        }
    }

    /// Returns a cloned direct KVM `irqfd` for `qidx` if MSI-X is enabled and the queue's
    /// vector has a valid programmed address (used by `vhost` for zero-exit completions).
    pub(crate) fn clone_queue_irqfd(
        &mut self,
        qidx: usize,
        irqs: &Arc<IrqRouter>,
    ) -> Option<EventFd> {
        self.attach_router(irqs);
        if !self.msix_enabled {
            return None;
        }
        let vec = self.queue_msix_vectors.get(qidx).copied()?;
        if vec == VIRTIO_MSI_NO_VECTOR || usize::from(vec) >= MSIX_MAX_VECTORS {
            return None;
        }
        let idx = usize::from(vec);
        if self.msix_table[idx].addr() == 0 {
            return None;
        }
        self.sync_binding(idx);
        self.msix_bindings[idx]
            .as_ref()
            .and_then(|b| b.irqfd.try_clone().ok())
    }

    pub(crate) fn signal_queue(&mut self, qidx: usize, irqs: Option<&Arc<IrqRouter>>) {
        if let Some(r) = irqs {
            self.attach_router(r);
        }
        if self.msix_enabled {
            let vec = self
                .queue_msix_vectors
                .get(qidx)
                .copied()
                .unwrap_or(VIRTIO_MSI_NO_VECTOR);
            self.signal_vector(vec);
        } else {
            self.isr_status |= 0x01;
            self.assert_intx();
        }
    }

    pub(crate) fn signal_config(&mut self, irqs: Option<&Arc<IrqRouter>>) {
        if let Some(r) = irqs {
            self.attach_router(r);
        }
        if self.msix_enabled {
            self.signal_vector(self.msix_config_vector);
        } else {
            self.isr_status |= 0x02;
            self.assert_intx();
        }
    }

    fn signal_vector(&mut self, vec: u16) {
        if vec == VIRTIO_MSI_NO_VECTOR || usize::from(vec) >= MSIX_MAX_VECTORS {
            return;
        }
        let idx = usize::from(vec);
        let entry = self.msix_table[idx];
        if self.msix_func_masked || entry.is_masked() {
            self.msix_pba |= 1u64 << idx;
            return;
        }
        if let Some(binding) = &self.msix_bindings[idx] {
            let _ = binding.irqfd.write(1);
            return;
        }
        let addr = entry.addr();
        if addr != 0
            && let Some(irqs) = &self.irqs
        {
            let _ = irqs.signal_msi(addr, entry.msg_data);
        }
    }

    fn sync_binding(&mut self, idx: usize) {
        let Some(irqs) = &self.irqs else {
            return;
        };
        let entry = self.msix_table[idx];
        let addr = entry.addr();
        if addr == 0 {
            return;
        }
        if let Some(binding) = &self.msix_bindings[idx] {
            let _ = irqs.update_msi_route(binding.gsi, addr, entry.msg_data);
        } else if let Ok((gsi, irqfd)) = irqs.allocate_msi_irqfd(addr, entry.msg_data) {
            self.msix_bindings[idx] = Some(MsixBinding { gsi, irqfd });
        }
    }

    fn replay_pending(&mut self, idx: usize) {
        if !self.msix_enabled || self.msix_func_masked || idx >= MSIX_MAX_VECTORS {
            return;
        }
        let bit = 1u64 << idx;
        if (self.msix_pba & bit) == 0 || self.msix_table[idx].is_masked() {
            return;
        }
        self.msix_pba &= !bit;
        self.signal_vector(idx as u16);
    }

    fn assert_intx(&mut self) {
        if !self.intx_asserted {
            self.intx_asserted = true;
            if let Some(irqs) = &self.irqs {
                let _ = irqs.set_irq_level(self.irq, true);
            }
        }
    }

    fn deassert_intx(&mut self) {
        if self.intx_asserted {
            self.intx_asserted = false;
            if let Some(irqs) = &self.irqs {
                let _ = irqs.set_irq_level(self.irq, false);
            }
        }
    }

    fn release_all_bindings(&mut self) {
        if let Some(irqs) = &self.irqs {
            for slot in &mut self.msix_bindings {
                if let Some(b) = slot.take() {
                    irqs.release_msi_gsi(b.gsi, Some(&b.irqfd));
                }
            }
        } else {
            for slot in &mut self.msix_bindings {
                *slot = None;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn msix_masking_sets_pba_and_unmask_clears_it() {
        let mut ctrl = InterruptController::new(10, 2);
        ctrl.queue_msix_vectors[0] = 1;
        // Program vector 1 with a non-zero address while still masked (default ctrl=1).
        ctrl.write_msix_table(16, &0xfee0_0000u32.to_le_bytes(), None);
        ctrl.set_msix_control(true, false);

        ctrl.signal_queue(0, None);
        let mut pba = [0u8; 8];
        ctrl.read_pba(0, &mut pba);
        assert_eq!(u64::from_le_bytes(pba), 1 << 1);

        // Unmask vector 1 -> PBA bit must be replayed & cleared.
        ctrl.write_msix_table(16 + 12, &0u32.to_le_bytes(), None);
        ctrl.read_pba(0, &mut pba);
        assert_eq!(u64::from_le_bytes(pba), 0);
    }

    #[test]
    fn intx_asserts_until_isr_read_or_reset() {
        let mut ctrl = InterruptController::new(11, 2);
        assert!(!ctrl.intx_asserted);
        ctrl.signal_queue(0, None);
        assert!(ctrl.intx_asserted);
        assert_eq!(ctrl.read_isr(), 0x01);
        assert!(!ctrl.intx_asserted);
        assert_eq!(ctrl.read_isr(), 0x00);

        ctrl.signal_config(None);
        assert!(ctrl.intx_asserted);
        ctrl.reset();
        assert!(!ctrl.intx_asserted);
        assert_eq!(ctrl.read_isr(), 0x00);
    }
}

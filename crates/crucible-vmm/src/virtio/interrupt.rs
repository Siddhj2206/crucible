//! Shared VirtIO PCI interrupt controller (MSI-X + level-triggered INTx).

use std::sync::Arc;

use vmm_sys_util::eventfd::EventFd;
use zerocopy::IntoBytes;

use crate::kvm::IrqRouter;
use crate::virtio::copy_cfg;

pub(crate) const MSIX_MAX_VECTORS: usize = 16;
pub(crate) const VIRTIO_MSI_NO_VECTOR: u16 = 0xffff;

/// MSI-X table entry: `[msg_addr_lo, msg_addr_hi, msg_data, vector_ctrl]`.
#[derive(Debug, Default, Clone, Copy)]
pub(crate) struct MsixEntry([u32; 4]);

impl MsixEntry {
    fn addr(self) -> u64 {
        (u64::from(self.0[1]) << 32) | u64::from(self.0[0])
    }
    fn data(self) -> u32 {
        self.0[2]
    }
    fn is_masked(self) -> bool {
        (self.0[3] & 1) != 0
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
    state: InterruptSnapshot,
    msix_bindings: [Option<MsixBinding>; MSIX_MAX_VECTORS],
    irqs: Option<Arc<IrqRouter>>,
}

impl Drop for InterruptController {
    fn drop(&mut self) {
        self.set_intx(false);
        self.release_all_bindings();
    }
}

impl InterruptController {
    pub(crate) fn new(irq: u32, num_queues: usize) -> Self {
        Self {
            irq,
            state: InterruptSnapshot {
                isr_status: 0,
                intx_asserted: false,
                msix_enabled: false,
                msix_func_masked: false,
                msix_config_vector: VIRTIO_MSI_NO_VECTOR,
                queue_msix_vectors: vec![VIRTIO_MSI_NO_VECTOR; num_queues],
                msix_table: [MsixEntry([0, 0, 0, 1]); MSIX_MAX_VECTORS],
                msix_pba: 0,
            },
            msix_bindings: std::array::from_fn(|_| None),
            irqs: None,
        }
    }

    pub(crate) fn msix_config_vector(&self) -> u16 {
        self.state.msix_config_vector
    }
    pub(crate) fn set_msix_config_vector(&mut self, vec: u16) {
        self.state.msix_config_vector = vec;
    }
    pub(crate) fn queue_msix_vector(&self, qidx: usize) -> u16 {
        self.state
            .queue_msix_vectors
            .get(qidx)
            .copied()
            .unwrap_or(VIRTIO_MSI_NO_VECTOR)
    }
    pub(crate) fn set_queue_msix_vector(&mut self, qidx: usize, vec: u16) {
        if let Some(slot) = self.state.queue_msix_vectors.get_mut(qidx) {
            *slot = vec;
        }
    }

    pub(crate) fn attach_router(&mut self, irqs: &Arc<IrqRouter>) {
        if self.irqs.is_none() {
            self.irqs = Some(Arc::clone(irqs));
        }
    }

    pub(crate) fn reset(&mut self) {
        self.state.isr_status = 0;
        self.set_intx(false);
        self.state.msix_pba = 0;
        self.state.msix_config_vector = VIRTIO_MSI_NO_VECTOR;
        self.state.queue_msix_vectors.fill(VIRTIO_MSI_NO_VECTOR);
        self.release_all_bindings();
    }

    pub(crate) fn snapshot(&self) -> InterruptSnapshot {
        self.state.clone()
    }

    pub(crate) fn restore(&mut self, snap: &InterruptSnapshot) {
        self.set_intx(false);
        self.release_all_bindings();
        let want_intx = snap.intx_asserted;
        self.state = snap.clone();
        self.state.intx_asserted = false;
        for idx in 0..MSIX_MAX_VECTORS {
            self.sync_binding(idx);
        }
        if want_intx && !self.state.msix_enabled {
            self.set_intx(true);
        }
    }

    pub(crate) fn set_msix_control(&mut self, enabled: bool, func_masked: bool) {
        self.state.msix_enabled = enabled;
        self.state.msix_func_masked = func_masked;
        if enabled {
            self.set_intx(false);
            if !func_masked {
                for idx in 0..MSIX_MAX_VECTORS {
                    self.replay_pending(idx);
                }
            }
        }
    }

    pub(crate) fn read_isr(&mut self) -> u8 {
        let val = self.state.isr_status;
        self.state.isr_status = 0;
        self.set_intx(false);
        val
    }

    pub(crate) fn read_msix_table(&self, offset: u64, data: &mut [u8]) {
        if let Some(entry) = self.state.msix_table.get((offset / 16) as usize) {
            copy_cfg(entry.0.as_bytes(), offset % 16, data);
        } else {
            data.fill(0);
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
        let Some(entry) = self.state.msix_table.get_mut(idx) else {
            return;
        };
        let bytes = entry.0.as_mut_bytes();
        for (i, &b) in data.iter().enumerate() {
            if let Some(dst) = bytes.get_mut(field + i) {
                *dst = b;
            }
        }
        self.sync_binding(idx);
        self.replay_pending(idx);
    }

    pub(crate) fn read_pba(&self, offset: u64, data: &mut [u8]) {
        copy_cfg(&self.state.msix_pba.to_le_bytes(), offset, data);
    }

    pub(crate) fn clone_queue_irqfd(
        &mut self,
        qidx: usize,
        irqs: &Arc<IrqRouter>,
    ) -> Option<EventFd> {
        self.attach_router(irqs);
        if !self.state.msix_enabled {
            return None;
        }
        let idx = usize::from(self.queue_msix_vector(qidx));
        if idx >= MSIX_MAX_VECTORS || self.state.msix_table[idx].addr() == 0 {
            return None;
        }
        self.sync_binding(idx);
        self.msix_bindings[idx]
            .as_ref()
            .and_then(|b| b.irqfd.try_clone().ok())
    }

    fn signal(&mut self, vec: u16, isr_bit: u8, irqs: Option<&Arc<IrqRouter>>) {
        if let Some(r) = irqs {
            self.attach_router(r);
        }
        if self.state.msix_enabled {
            self.signal_vector(vec);
        } else {
            self.state.isr_status |= isr_bit;
            self.set_intx(true);
        }
    }

    pub(crate) fn signal_queue(&mut self, qidx: usize, irqs: Option<&Arc<IrqRouter>>) {
        self.signal(self.queue_msix_vector(qidx), 0x01, irqs);
    }

    pub(crate) fn signal_config(&mut self, irqs: Option<&Arc<IrqRouter>>) {
        self.signal(self.state.msix_config_vector, 0x02, irqs);
    }

    fn signal_vector(&mut self, vec: u16) {
        let idx = usize::from(vec);
        if vec == VIRTIO_MSI_NO_VECTOR || idx >= MSIX_MAX_VECTORS {
            return;
        }
        let entry = self.state.msix_table[idx];
        if self.state.msix_func_masked || entry.is_masked() {
            self.state.msix_pba |= 1u64 << idx;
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
            let _ = irqs.signal_msi(addr, entry.data());
        }
    }

    fn sync_binding(&mut self, idx: usize) {
        let Some(irqs) = &self.irqs else { return };
        let entry = self.state.msix_table[idx];
        let addr = entry.addr();
        if addr == 0 {
            return;
        }
        if let Some(binding) = &self.msix_bindings[idx] {
            let _ = irqs.update_msi_route(binding.gsi, addr, entry.data());
        } else if let Ok((gsi, irqfd)) = irqs.allocate_msi_irqfd(addr, entry.data()) {
            self.msix_bindings[idx] = Some(MsixBinding { gsi, irqfd });
        }
    }

    fn replay_pending(&mut self, idx: usize) {
        if !self.state.msix_enabled || self.state.msix_func_masked || idx >= MSIX_MAX_VECTORS {
            return;
        }
        let bit = 1u64 << idx;
        if (self.state.msix_pba & bit) == 0 || self.state.msix_table[idx].is_masked() {
            return;
        }
        self.state.msix_pba &= !bit;
        self.signal_vector(idx as u16);
    }

    fn set_intx(&mut self, asserted: bool) {
        if self.state.intx_asserted != asserted {
            self.state.intx_asserted = asserted;
            if let Some(irqs) = &self.irqs {
                let _ = irqs.set_irq_level(self.irq, asserted);
            }
        }
    }

    fn release_all_bindings(&mut self) {
        for slot in &mut self.msix_bindings {
            if let Some(b) = slot.take()
                && let Some(irqs) = &self.irqs
            {
                irqs.release_msi_gsi(b.gsi, Some(&b.irqfd));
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
        ctrl.set_queue_msix_vector(0, 1);
        ctrl.write_msix_table(16, &0xfee0_0000u32.to_le_bytes(), None);
        ctrl.set_msix_control(true, false);

        ctrl.signal_queue(0, None);
        let mut pba = [0u8; 8];
        ctrl.read_pba(0, &mut pba);
        assert_eq!(u64::from_le_bytes(pba), 1 << 1);

        ctrl.write_msix_table(16 + 12, &0u32.to_le_bytes(), None);
        ctrl.read_pba(0, &mut pba);
        assert_eq!(u64::from_le_bytes(pba), 0);
    }

    #[test]
    fn intx_asserts_until_isr_read_or_reset() {
        let mut ctrl = InterruptController::new(11, 2);
        assert!(!ctrl.state.intx_asserted);
        ctrl.signal_queue(0, None);
        assert!(ctrl.state.intx_asserted);
        assert_eq!(ctrl.read_isr(), 0x01);
        assert!(!ctrl.state.intx_asserted);
        assert_eq!(ctrl.read_isr(), 0x00);

        ctrl.signal_config(None);
        assert!(ctrl.state.intx_asserted);
        ctrl.reset();
        assert!(!ctrl.state.intx_asserted);
        assert_eq!(ctrl.read_isr(), 0x00);
    }
}

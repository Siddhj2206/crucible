use std::io::{self, Write};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use vm_superio::Trigger;
use vm_superio::serial::{NoEvents, Serial, SerialState};

/// Standard COM1 I/O port base address and IRQ line.
pub const COM1_PORT_BASE: u16 = 0x3f8;
pub const COM1_PORT_END: u16 = 0x3ff;
pub const COM1_IRQ: u32 = 4;

const MAX_TX_LOG_BYTES: usize = 256 * 1024;

#[derive(Debug, Clone)]
pub struct SerialSnapshot(SerialState);

#[derive(Clone, Default)]
struct IrqFlag(Arc<AtomicBool>);

impl Trigger for IrqFlag {
    type E = io::Error;
    fn trigger(&self) -> io::Result<()> {
        self.0.store(true, Ordering::Relaxed);
        Ok(())
    }
}

struct TxSink {
    log: Vec<u8>,
    on_tx: Option<Box<dyn FnMut(u8) + Send>>,
}

impl Write for TxSink {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        for &b in buf {
            if self.log.len() >= MAX_TX_LOG_BYTES {
                self.log.drain(..MAX_TX_LOG_BYTES / 4);
            }
            self.log.push(b);
            if let Some(cb) = self.on_tx.as_mut() {
                cb(b);
            }
        }
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// Spec-compliant 16550A UART emulation for `COM1` backed by `vm-superio`.
pub struct Serial16550 {
    inner: Serial<IrqFlag, NoEvents, TxSink>,
    irq: IrqFlag,
}

impl Default for Serial16550 {
    fn default() -> Self {
        Self::new()
    }
}

impl Serial16550 {
    pub fn new() -> Self {
        let irq = IrqFlag::default();
        let sink = TxSink {
            log: Vec::new(),
            on_tx: None,
        };
        Self {
            inner: Serial::new(irq.clone(), sink),
            irq,
        }
    }

    pub fn with_tx_callback(mut self, cb: impl FnMut(u8) + Send + 'static) -> Self {
        self.inner.writer_mut().on_tx = Some(Box::new(cb));
        self
    }

    pub fn snapshot(&self) -> SerialSnapshot {
        SerialSnapshot(self.inner.state())
    }

    pub fn restore(&mut self, snap: &SerialSnapshot) {
        let old = std::mem::replace(
            &mut self.inner,
            Serial::new(
                self.irq.clone(),
                TxSink {
                    log: Vec::new(),
                    on_tx: None,
                },
            ),
        );
        let sink = old.into_writer();
        self.irq.0.store(false, Ordering::Relaxed);
        if let Ok(restored) = Serial::from_state(&snap.0, self.irq.clone(), NoEvents, sink) {
            self.inner = restored;
        }
    }

    pub fn enqueue_input(&mut self, bytes: &[u8]) -> bool {
        let cap = self.inner.fifo_capacity();
        if cap > 0 && !bytes.is_empty() {
            let _ = self.inner.enqueue_raw_bytes(&bytes[..bytes.len().min(cap)]);
        }
        self.irq.0.swap(false, Ordering::Relaxed) || self.should_raise_irq()
    }

    pub fn output_bytes(&self) -> &[u8] {
        &self.inner.writer().log
    }

    pub fn output_string(&self) -> String {
        String::from_utf8_lossy(&self.inner.writer().log).into_owned()
    }

    pub fn should_raise_irq(&self) -> bool {
        let s = self.inner.state();
        let rx = (s.interrupt_enable & 0x01) != 0 && !s.in_buffer.is_empty();
        let tx = (s.interrupt_enable & 0x02) != 0 && (s.interrupt_identification & 0x02) != 0;
        rx || tx
    }

    pub fn read(&mut self, offset: u16) -> u8 {
        self.inner.read(offset as u8)
    }

    pub fn write(&mut self, offset: u16, value: u8) -> bool {
        self.irq.0.store(false, Ordering::Relaxed);
        let _ = self.inner.write(offset as u8, value);
        self.irq.0.swap(false, Ordering::Relaxed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn serial_tx_and_rx_fifo_work() {
        let mut uart = Serial16550::new();
        assert_ne!(uart.read(5) & 0x20, 0);
        uart.write(0, b'h');
        uart.write(0, b'i');
        assert_eq!(uart.output_string(), "hi");

        uart.write(1, 0x01);
        assert!(uart.enqueue_input(b"ok"));
        assert_eq!(uart.read(0), b'o');
        assert_eq!(uart.read(0), b'k');
        assert!(!uart.should_raise_irq());
    }
}

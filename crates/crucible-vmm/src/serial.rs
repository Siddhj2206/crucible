use std::collections::VecDeque;

/// Standard COM1 I/O port base address and IRQ line.
pub const COM1_PORT_BASE: u16 = 0x3f8;
pub const COM1_PORT_END: u16 = 0x3ff;
pub const COM1_IRQ: u32 = 4;

const REG_DATA: u16 = 0; // RBR / THR (or DLL when DLAB=1)
const REG_IER: u16 = 1; // Interrupt Enable (or DLM when DLAB=1)
const REG_IIR: u16 = 2; // Interrupt Identification (read) / FCR (write)
const REG_LCR: u16 = 3; // Line Control
const REG_MCR: u16 = 4; // Modem Control
const REG_LSR: u16 = 5; // Line Status
const REG_MSR: u16 = 6; // Modem Status
const REG_SCR: u16 = 7; // Scratch

const LCR_DLAB: u8 = 0x80;
const LSR_DATA_READY: u8 = 0x01;
const LSR_THR_EMPTY: u8 = 0x20;
const LSR_TEMT: u8 = 0x40;

const IER_RX_AVAILABLE: u8 = 0x01;
const IER_THR_EMPTY: u8 = 0x02;

const IIR_NO_INT: u8 = 0x01;
const IIR_THR_EMPTY: u8 = 0x02;
const IIR_RX_DATA: u8 = 0x04;
const IIR_FIFO_ENABLED: u8 = 0xc0;

#[derive(Debug, Clone)]
pub struct SerialSnapshot {
    ier: u8,
    lcr: u8,
    mcr: u8,
    scr: u8,
    dll: u8,
    dlm: u8,
    thr_empty_irq_pending: bool,
    rx_fifo: VecDeque<u8>,
}

/// Minimal, spec-compliant 16550A UART emulation for `COM1`.
///
/// Captures guest TX bytes into an internal buffer (and optional streaming callback)
/// and supports injecting host RX bytes with proper IRQ assertion.
pub struct Serial16550 {
    ier: u8,
    lcr: u8,
    mcr: u8,
    scr: u8,
    dll: u8,
    dlm: u8,
    thr_empty_irq_pending: bool,
    rx_fifo: VecDeque<u8>,
    tx_log: Vec<u8>,
    on_tx: Option<Box<dyn FnMut(u8) + Send>>,
}

impl Default for Serial16550 {
    fn default() -> Self {
        Self::new()
    }
}

impl Serial16550 {
    pub fn new() -> Self {
        Self {
            ier: 0,
            lcr: 0x03, // 8N1
            mcr: 0x08, // OUT2 enabled
            scr: 0,
            dll: 0x0c, // 9600 baud default
            dlm: 0,
            thr_empty_irq_pending: false,
            rx_fifo: VecDeque::new(),
            tx_log: Vec::new(),
            on_tx: None,
        }
    }

    pub fn with_tx_callback(mut self, cb: impl FnMut(u8) + Send + 'static) -> Self {
        self.on_tx = Some(Box::new(cb));
        self
    }

    pub fn snapshot(&self) -> SerialSnapshot {
        SerialSnapshot {
            ier: self.ier,
            lcr: self.lcr,
            mcr: self.mcr,
            scr: self.scr,
            dll: self.dll,
            dlm: self.dlm,
            thr_empty_irq_pending: self.thr_empty_irq_pending,
            rx_fifo: self.rx_fifo.clone(),
        }
    }

    pub fn restore(&mut self, snap: &SerialSnapshot) {
        self.ier = snap.ier;
        self.lcr = snap.lcr;
        self.mcr = snap.mcr;
        self.scr = snap.scr;
        self.dll = snap.dll;
        self.dlm = snap.dlm;
        self.thr_empty_irq_pending = snap.thr_empty_irq_pending;
        self.rx_fifo = snap.rx_fifo.clone();
    }

    /// Queues host-to-guest input bytes. Returns `true` if COM1 should assert its IRQ.
    pub fn enqueue_input(&mut self, bytes: &[u8]) -> bool {
        self.rx_fifo.extend(bytes);
        self.should_raise_irq()
    }

    /// Returns all bytes transmitted by the guest so far.
    pub fn output_bytes(&self) -> &[u8] {
        &self.tx_log
    }

    /// Returns all guest output decoded lossily as UTF-8.
    pub fn output_string(&self) -> String {
        String::from_utf8_lossy(&self.tx_log).into_owned()
    }

    pub fn should_raise_irq(&self) -> bool {
        let rx_irq = (self.ier & IER_RX_AVAILABLE) != 0 && !self.rx_fifo.is_empty();
        let tx_irq = (self.ier & IER_THR_EMPTY) != 0 && self.thr_empty_irq_pending;
        rx_irq || tx_irq
    }

    fn dlab(&self) -> bool {
        (self.lcr & LCR_DLAB) != 0
    }

    /// Handles an I/O port read at `offset = port - COM1_PORT_BASE`.
    pub fn read(&mut self, offset: u16) -> u8 {
        match offset {
            REG_DATA => {
                if self.dlab() {
                    self.dll
                } else {
                    self.rx_fifo.pop_front().unwrap_or(0)
                }
            }
            REG_IER => {
                if self.dlab() {
                    self.dlm
                } else {
                    self.ier
                }
            }
            REG_IIR => {
                if (self.ier & IER_RX_AVAILABLE) != 0 && !self.rx_fifo.is_empty() {
                    IIR_FIFO_ENABLED | IIR_RX_DATA
                } else if (self.ier & IER_THR_EMPTY) != 0 && self.thr_empty_irq_pending {
                    self.thr_empty_irq_pending = false;
                    IIR_FIFO_ENABLED | IIR_THR_EMPTY
                } else {
                    IIR_FIFO_ENABLED | IIR_NO_INT
                }
            }
            REG_LCR => self.lcr,
            REG_MCR => self.mcr,
            REG_LSR => {
                let mut lsr = LSR_THR_EMPTY | LSR_TEMT;
                if !self.rx_fifo.is_empty() {
                    lsr |= LSR_DATA_READY;
                }
                lsr
            }
            REG_MSR => 0xb0, // DCD | DSR | CTS asserted
            REG_SCR => self.scr,
            _ => 0,
        }
    }

    /// Handles an I/O port write at `offset = port - COM1_PORT_BASE`.
    /// Returns `true` if COM1 should assert its IRQ.
    pub fn write(&mut self, offset: u16, value: u8) -> bool {
        match offset {
            REG_DATA => {
                if self.dlab() {
                    self.dll = value;
                } else {
                    const MAX_TX_LOG_BYTES: usize = 256 * 1024;
                    if self.tx_log.len() >= MAX_TX_LOG_BYTES {
                        let drop_n = MAX_TX_LOG_BYTES / 4;
                        self.tx_log.drain(..drop_n);
                    }
                    self.tx_log.push(value);
                    if let Some(cb) = self.on_tx.as_mut() {
                        cb(value);
                    }
                    self.thr_empty_irq_pending = true;
                }
            }
            REG_IER => {
                if self.dlab() {
                    self.dlm = value;
                } else {
                    let prev_tx = self.ier & IER_THR_EMPTY;
                    self.ier = value & 0x0f;
                    if prev_tx == 0 && (self.ier & IER_THR_EMPTY) != 0 {
                        self.thr_empty_irq_pending = true;
                    }
                }
            }
            REG_IIR => {
                // FCR write: bit 1 clears RX FIFO.
                if (value & 0x02) != 0 {
                    self.rx_fifo.clear();
                }
            }
            REG_LCR => self.lcr = value,
            REG_MCR => self.mcr = value,
            REG_SCR => self.scr = value,
            _ => {}
        }
        self.should_raise_irq()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn serial_tx_and_rx_fifo_work() {
        let mut uart = Serial16550::new();
        // LSR should advertise THR empty immediately.
        assert_ne!(uart.read(REG_LSR) & LSR_THR_EMPTY, 0);
        // Write "hi"
        uart.write(REG_DATA, b'h');
        uart.write(REG_DATA, b'i');
        assert_eq!(uart.output_string(), "hi");

        // Enable RX interrupt and feed input
        uart.write(REG_IER, IER_RX_AVAILABLE);
        assert!(uart.enqueue_input(b"ok"));
        assert_eq!(uart.read(REG_DATA), b'o');
        assert_eq!(uart.read(REG_DATA), b'k');
        assert!(!uart.should_raise_irq());
    }
}

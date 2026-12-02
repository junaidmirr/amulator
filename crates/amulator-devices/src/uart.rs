use std::collections::VecDeque;
use std::io::Write;

use crate::bus::Device;
use crate::snapshot::{
    Result as SnapResult, Snapshot, SnapshotError, SnapshotReader, SnapshotWriter,
};

pub const COM1_PORT: u16 = 0x3f8;
pub const COM1_IRQ: u8 = 4;

const LSR_DR: u8 = 1 << 0;
const LSR_THRE: u8 = 1 << 5;
const LSR_TEMT: u8 = 1 << 6;

const IER_RX_AVAIL: u8 = 1 << 0;
const IER_THRE: u8 = 1 << 1;

/// Minimal 8250/16550 UART for serial console I/O.
pub struct Uart8250 {
    tx_sink: Box<dyn Write + Send>,
    rx_fifo: VecDeque<u8>,
    ier: u8,
    lcr: u8,
    mcr: u8,
    scr: u8,
    dll: u8,
    dlm: u8,
    thre_pending: bool,
}

impl Uart8250 {
    pub fn new(tx_sink: Box<dyn Write + Send>) -> Self {
        Self {
            tx_sink,
            rx_fifo: VecDeque::new(),
            ier: 0,
            lcr: 0,
            mcr: 0,
            scr: 0,
            dll: 0x0c,
            dlm: 0,
            thre_pending: false,
        }
    }

    /// Pushes host input bytes into the guest RX FIFO.
    pub fn push_rx(&mut self, bytes: &[u8]) {
        self.rx_fifo.extend(bytes);
    }

    /// Returns `true` if the UART is currently asserting its IRQ line.
    pub fn irq_pending(&self) -> bool {
        let rx_irq = (self.ier & IER_RX_AVAIL) != 0 && !self.rx_fifo.is_empty();
        let tx_irq = (self.ier & IER_THRE) != 0 && self.thre_pending;
        rx_irq || tx_irq
    }

    fn dlab(&self) -> bool {
        (self.lcr & 0x80) != 0
    }
}

impl Snapshot for Uart8250 {
    fn save_state(&self, w: &mut SnapshotWriter) -> SnapResult<()> {
        w.write_u8(self.ier);
        w.write_u8(self.lcr);
        w.write_u8(self.mcr);
        w.write_u8(self.scr);
        w.write_u8(self.dll);
        w.write_u8(self.dlm);
        w.write_bool(self.thre_pending);
        let rx: Vec<u8> = self.rx_fifo.iter().copied().collect();
        w.write_bytes(&rx)?;
        Ok(())
    }

    fn restore_state(&mut self, r: &mut SnapshotReader<'_>, version: u32) -> SnapResult<()> {
        if version != 1 {
            return Err(SnapshotError::UnsupportedVersion {
                expected: 1,
                got: version,
            });
        }
        self.ier = r.read_u8()?;
        self.lcr = r.read_u8()?;
        self.mcr = r.read_u8()?;
        self.scr = r.read_u8()?;
        self.dll = r.read_u8()?;
        self.dlm = r.read_u8()?;
        self.thre_pending = r.read_bool()?;
        let rx = r.read_bytes(65536)?;
        self.rx_fifo = rx.into();
        r.finish()
    }
}

impl Device for Uart8250 {
    fn pio_read(&mut self, port: u16, _size: u8) -> u32 {
        let offset = port.saturating_sub(COM1_PORT);
        let val = match offset {
            0 => {
                if self.dlab() {
                    self.dll
                } else {
                    self.rx_fifo.pop_front().unwrap_or(0)
                }
            }
            1 => {
                if self.dlab() {
                    self.dlm
                } else {
                    self.ier
                }
            }
            2 => {
                // IIR: bit 0 = 0 when IRQ pending
                if (self.ier & IER_RX_AVAIL) != 0 && !self.rx_fifo.is_empty() {
                    0x04 // Received data available
                } else if (self.ier & IER_THRE) != 0 && self.thre_pending {
                    self.thre_pending = false;
                    0x02 // THR empty
                } else {
                    0x01 // No interrupt pending
                }
            }
            3 => self.lcr,
            4 => self.mcr,
            5 => {
                let mut lsr = LSR_THRE | LSR_TEMT;
                if !self.rx_fifo.is_empty() {
                    lsr |= LSR_DR;
                }
                lsr
            }
            6 => 0xb0, // DCD | DSR | CTS
            7 => self.scr,
            _ => 0xff,
        };
        u32::from(val)
    }

    fn pio_write(&mut self, port: u16, _size: u8, val: u32) {
        let offset = port.saturating_sub(COM1_PORT);
        let byte = (val & 0xff) as u8;
        match offset {
            0 => {
                if self.dlab() {
                    self.dll = byte;
                } else {
                    let _ = self.tx_sink.write_all(&[byte]);
                    let _ = self.tx_sink.flush();
                    self.thre_pending = true;
                }
            }
            1 => {
                if self.dlab() {
                    self.dlm = byte;
                } else {
                    self.ier = byte & 0x0f;
                    if (self.ier & IER_THRE) != 0 {
                        self.thre_pending = true;
                    }
                }
            }
            2 if (byte & 0x02) != 0 => {
                // FCR: bit 1 clears RX FIFO
                self.rx_fifo.clear();
            }
            3 => self.lcr = byte,
            4 => self.mcr = byte,
            7 => self.scr = byte,
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use super::*;

    struct VecSink(Arc<Mutex<Vec<u8>>>);
    impl Write for VecSink {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn uart_tx_rx_and_irq() {
        let out = Arc::new(Mutex::new(Vec::new()));
        let mut uart = Uart8250::new(Box::new(VecSink(out.clone())));

        uart.pio_write(COM1_PORT, 1, u32::from(b'h'));
        uart.pio_write(COM1_PORT, 1, u32::from(b'i'));
        assert_eq!(&*out.lock().unwrap(), b"hi");

        // Enable RX interrupt, push byte, verify LSR.DR and irq_pending
        uart.pio_write(COM1_PORT + 1, 1, u32::from(IER_RX_AVAIL));
        assert!(!uart.irq_pending());
        uart.push_rx(b"x");
        assert!(uart.irq_pending());
        assert_eq!(uart.pio_read(COM1_PORT + 5, 1) & u32::from(LSR_DR), 1);
        assert_eq!(uart.pio_read(COM1_PORT, 1), u32::from(b'x'));
        assert!(!uart.irq_pending());
    }
}

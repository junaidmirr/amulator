//! Minimal x86 platform devices for Amulator (8250 UART, 8259 PIC, 8254 PIT, LAPIC, Bus).

pub mod bus;
pub mod cmos;
pub mod ioapic;
pub mod lapic;
pub mod pci;
pub mod pic;
pub mod pit;
pub mod snapshot;
pub mod uart;

pub use bus::{Bus, Device};
pub use cmos::CmosRtc;
pub use ioapic::{IoApic, IOAPIC_BASE, IOAPIC_SIZE};
pub use lapic::{
    set_current_vcpu_id, Lapic, LapicCluster, IA32_TSC_DEADLINE_MSR, LAPIC_BASE, LAPIC_SIZE,
};
pub use pci::{PciDevice, PciHostBridge, PCI_CONFIG_ADDR_PORT, PCI_CONFIG_DATA_PORT};
pub use pic::Pic8259;
pub use pit::{Pit8254, PIT_IRQ};
pub use uart::{Uart8250, COM1_IRQ, COM1_PORT};

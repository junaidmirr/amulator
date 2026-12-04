//! Virtual Machine Monitor (VMM) core for Amulator.

pub mod acpi;
pub mod boot;
pub mod control;
pub mod cpu_emul;
pub mod error;
pub mod event;
pub mod guest;
pub mod memory;
pub mod snapshot;
pub mod vmm;

pub use amulator_virtio::GpuMode;
pub use error::{Result, VmmError};
pub use memory::GuestMemory;
pub use vmm::{
    boot_linux, boot_linux_with_config, boot_linux_with_display, run_hello_guest, BootConfig,
    DiskConfig, GuestMode, RunStats, StopReason, TransportKind, DEFAULT_LINUX_RAM_SIZE,
};

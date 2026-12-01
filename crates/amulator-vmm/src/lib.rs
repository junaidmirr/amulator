//! Virtual Machine Monitor (VMM) core for Amulator.

pub mod boot;
pub mod cpu_emul;
pub mod error;
pub mod guest;
pub mod memory;
pub mod vmm;

pub use error::{Result, VmmError};
pub use memory::GuestMemory;
pub use vmm::{
    boot_linux, run_hello_guest, GuestMode, RunStats, StopReason, DEFAULT_LINUX_RAM_SIZE,
};

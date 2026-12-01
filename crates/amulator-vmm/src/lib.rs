//! Virtual Machine Monitor (VMM) core for Amulator.

pub mod error;
pub mod guest;
pub mod memory;
pub mod vmm;

pub use error::{Result, VmmError};
pub use memory::GuestMemory;
pub use vmm::{run_hello_guest, run_vcpu_loop, GuestMode, RunStats, StopReason};

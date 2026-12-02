//! Hypervisor abstraction layer for Amulator.

pub mod error;
#[cfg(all(target_os = "macos", target_arch = "x86_64"))]
pub mod hvf;
pub mod traits;

pub use error::{HvError, Result};
#[cfg(all(target_os = "macos", target_arch = "x86_64"))]
pub use hvf::HvfHypervisor;
pub use traits::{
    Hypervisor, MemPerm, Reg, Segment, SegmentReg, Vcpu, VcpuInterruptHandle, VcpuSnapshot, Vm,
    VmExit,
};

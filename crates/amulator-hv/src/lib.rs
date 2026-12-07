//! Hypervisor abstraction layer for Amulator.

pub mod error;
#[cfg(all(target_os = "macos", target_arch = "x86_64"))]
pub mod hvf;
pub mod traits;
#[cfg(all(target_os = "windows", target_arch = "x86_64"))]
pub mod whpx;

pub use error::{HvError, Result};
#[cfg(all(target_os = "macos", target_arch = "x86_64"))]
pub use hvf::HvfHypervisor;
#[cfg(all(target_os = "windows", target_arch = "x86_64"))]
pub use whpx::WhpxHypervisor;

#[cfg(all(target_os = "macos", target_arch = "x86_64"))]
pub type HostHypervisor = HvfHypervisor;
#[cfg(all(target_os = "windows", target_arch = "x86_64"))]
pub type HostHypervisor = WhpxHypervisor;
pub use traits::{
    Hypervisor, MemPerm, Reg, Segment, SegmentReg, Vcpu, VcpuInterruptHandle, VcpuSnapshot, Vm,
    VmExit,
};

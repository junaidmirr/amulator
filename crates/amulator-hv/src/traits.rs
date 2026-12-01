use crate::error::Result;

/// Backend-agnostic x86_64 general, control, and descriptor registers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reg {
    Rip,
    Rflags,
    Rax,
    Rcx,
    Rdx,
    Rbx,
    Rsi,
    Rdi,
    Rsp,
    Rbp,
    R8,
    R9,
    R10,
    R11,
    R12,
    R13,
    R14,
    R15,
    Cr0,
    Cr2,
    Cr3,
    Cr4,
    IdtBase,
    IdtLimit,
    GdtBase,
    GdtLimit,
}

/// x86 segment register selector.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Segment {
    Cs,
    Ss,
    Ds,
    Es,
    Fs,
    Gs,
}

/// Full segment register state (selector, base, limit, and access rights).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SegmentReg {
    pub selector: u16,
    pub base: u64,
    pub limit: u32,
    pub access_rights: u32,
}

/// Guest physical memory permissions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MemPerm(u8);

impl MemPerm {
    pub const READ: Self = Self(1 << 0);
    pub const WRITE: Self = Self(1 << 1);
    pub const EXEC: Self = Self(1 << 2);
    pub const RW: Self = Self((1 << 0) | (1 << 1));
    pub const RWX: Self = Self((1 << 0) | (1 << 1) | (1 << 2));

    pub const fn contains(self, other: Self) -> bool {
        (self.0 & other.0) == other.0
    }
}

impl std::ops::BitOr for MemPerm {
    type Output = Self;

    fn bitor(self, rhs: Self) -> Self::Output {
        Self(self.0 | rhs.0)
    }
}

/// Reason a vCPU exited back to the VMM.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VmExit {
    /// Guest executed `HLT`.
    Hlt { insn_len: u64 },
    /// Guest executed an `OUT` port I/O instruction.
    IoOut {
        port: u16,
        size: u8,
        data: u32,
        insn_len: u64,
    },
    /// Guest executed an `IN` port I/O instruction.
    IoIn {
        port: u16,
        size: u8,
        insn_len: u64,
    },
    /// Unhandled or platform-specific exit.
    Unknown { reason: u64, qualification: u64 },
}

/// Top-level hypervisor backend entry point.
pub trait Hypervisor {
    type Vm: Vm;

    /// Returns `true` if this hypervisor backend is supported on the current host.
    fn is_supported(&self) -> bool;

    /// Creates a new virtual machine instance.
    fn create_vm(&self) -> Result<Self::Vm>;
}

/// A virtual machine with guest physical address space and vCPUs.
pub trait Vm {
    type Vcpu: Vcpu;

    /// Maps a host memory region into guest physical address space.
    ///
    /// # Safety
    /// `host_addr` must point to a valid, page-aligned allocation of at least `size` bytes
    /// that remains valid and unmoved until `unmap_memory` or `Vm` drop.
    unsafe fn map_memory(
        &mut self,
        host_addr: *const u8,
        guest_addr: u64,
        size: usize,
        perm: MemPerm,
    ) -> Result<()>;

    /// Unmaps a previously mapped guest physical memory region.
    fn unmap_memory(&mut self, guest_addr: u64, size: usize) -> Result<()>;

    /// Creates a new vCPU bound to the calling thread.
    fn create_vcpu(&mut self) -> Result<Self::Vcpu>;
}

/// A single virtual CPU.
pub trait Vcpu {
    /// Runs the vCPU until the next VM exit.
    fn run(&mut self) -> Result<VmExit>;

    /// Reads an architectural register.
    fn read_reg(&self, reg: Reg) -> Result<u64>;

    /// Writes an architectural register.
    fn write_reg(&mut self, reg: Reg, val: u64) -> Result<()>;

    /// Sets a segment register (selector, base, limit, access rights).
    fn set_segment(&mut self, seg: Segment, val: SegmentReg) -> Result<()>;

    /// Configures the vCPU for 16-bit real mode execution.
    fn configure_real_mode(&mut self) -> Result<()>;

    /// Configures the vCPU for 64-bit long mode execution with the given `CR3` page table root.
    fn configure_long_mode(&mut self, cr3: u64) -> Result<()>;

    /// Advances `RIP` past the current instruction.
    fn advance_rip(&mut self, insn_len: u64) -> Result<()> {
        let rip = self.read_reg(Reg::Rip)?;
        self.write_reg(Reg::Rip, rip.wrapping_add(insn_len))
    }
}

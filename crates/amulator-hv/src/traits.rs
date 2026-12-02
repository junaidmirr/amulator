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
    Cr8,
    Xcr0,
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
    Tr,
    Ldtr,
}

/// Complete architectural and hypervisor-level state for a single vCPU.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VcpuSnapshot {
    pub gprs: [u64; 18],
    pub cr0: u64,
    pub cr2: u64,
    pub cr3: u64,
    pub cr4: u64,
    pub cr8: u64,
    pub xcr0: u64,
    pub efer: u64,
    pub vmentry_controls: u32,
    pub idt_base: u64,
    pub idt_limit: u32,
    pub gdt_base: u64,
    pub gdt_limit: u32,
    pub segments: [SegmentReg; 8],
    pub msrs: Vec<(u32, u64)>,
    pub fpstate: Vec<u8>,
    pub interruptibility: u32,
    pub activity_state: u32,
    pub vmentry_irq_info: u32,
    pub guest_tsc: u64,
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
    IoIn { port: u16, size: u8, insn_len: u64 },
    /// Guest executed `CPUID`.
    Cpuid { rax: u32, rcx: u32, insn_len: u64 },
    /// Guest executed `RDMSR`.
    Rdmsr { msr: u32, insn_len: u64 },
    /// Guest executed `WRMSR`.
    Wrmsr { msr: u32, val: u64, insn_len: u64 },
    /// Guest accessed a control register (`MOV CRn`).
    CrAccess {
        cr: u8,
        is_write: bool,
        gpr: u8,
        insn_len: u64,
    },
    /// Guest accessed an unmapped or permission-faulted guest physical address.
    EptViolation {
        gpa: u64,
        is_read: bool,
        is_write: bool,
        is_exec: bool,
    },
    /// Guest hit a triple fault.
    TripleFault,
    /// Interrupt window opened (ready to inject a pending external IRQ).
    IrqWindow,
    /// Unhandled or platform-specific exit.
    Unknown { reason: u64, qualification: u64 },
}

/// Top-level hypervisor backend entry point.
pub trait Hypervisor {
    type Vm: Vm + Send + Sync;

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

/// Thread-safe handle to force a VM exit on a running vCPU.
pub trait VcpuInterruptHandle: Send + Sync {
    /// Forces an immediate VM exit on the target vCPU.
    fn interrupt(&self);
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

    /// Configures the vCPU for 32-bit flat protected mode with the given GDT.
    fn configure_protected_mode(&mut self, gdt_base: u64, gdt_limit: u16) -> Result<()>;

    /// Reads `IA32_EFER`.
    fn read_efer(&self) -> Result<u64>;

    /// Writes `IA32_EFER`.
    fn write_efer(&mut self, val: u64) -> Result<()>;

    /// Injects an external maskable interrupt vector on the next VM entry.
    fn inject_irq(&mut self, vector: u8) -> Result<()>;

    /// Enables or disables VM exit when the guest interrupt window opens.
    fn set_irq_window_exit(&mut self, enable: bool) -> Result<()>;

    /// Returns `true` if the guest can currently accept a maskable external interrupt.
    fn is_interrupt_window_open(&self) -> Result<bool>;

    /// Returns a thread-safe handle to kick this vCPU out of guest execution.
    fn interrupt_handle(&self) -> std::sync::Arc<dyn VcpuInterruptHandle>;

    /// Captures full vCPU state for snapshotting.
    fn save_state(&self) -> Result<VcpuSnapshot>;

    /// Restores full vCPU state from a snapshot.
    fn restore_state(&mut self, state: &VcpuSnapshot) -> Result<()>;

    /// Reads the current guest Time Stamp Counter (`IA32_TSC`).
    fn read_guest_tsc(&self) -> Result<u64>;

    /// Advances `RIP` past the current instruction.
    fn advance_rip(&mut self, insn_len: u64) -> Result<()> {
        let rip = self.read_reg(Reg::Rip)?;
        self.write_reg(Reg::Rip, rip.wrapping_add(insn_len))
    }
}

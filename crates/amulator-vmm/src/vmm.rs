use std::io::Write;

use amulator_hv::{Hypervisor, MemPerm, Reg, Vcpu, Vm, VmExit};
use tracing::{debug, warn};

use crate::error::Result;
use crate::guest::{
    build_long_mode_hello, build_real_mode_hello, setup_identity_page_tables, GUEST_CODE_ADDR,
    PML4_ADDR, SERIAL_PORT,
};
use crate::memory::GuestMemory;

/// Guest CPU mode for the Phase 1 test runner.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GuestMode {
    RealMode,
    LongMode,
}

/// Reason the vCPU run loop stopped.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StopReason {
    Halted,
    UnknownExit { reason: u64, qualification: u64 },
}

/// Summary of a guest run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RunStats {
    pub stop_reason: StopReason,
    pub exits: u64,
}

/// Runs a vCPU until `HLT` or an unhandled exit, forwarding `SERIAL_PORT` writes to `serial_out`.
pub fn run_vcpu_loop<V: Vcpu, W: Write>(vcpu: &mut V, serial_out: &mut W) -> Result<RunStats> {
    let mut exits = 0u64;
    loop {
        let exit = vcpu.run()?;
        exits += 1;
        match exit {
            VmExit::Hlt { .. } => {
                debug!(exits, "guest executed HLT");
                return Ok(RunStats {
                    stop_reason: StopReason::Halted,
                    exits,
                });
            }
            VmExit::IoOut {
                port,
                data,
                insn_len,
                ..
            } => {
                if port == SERIAL_PORT {
                    let byte = (data & 0xff) as u8;
                    serial_out.write_all(&[byte])?;
                    serial_out.flush()?;
                } else {
                    debug!(port = format_args!("{port:#x}"), data, "ignored IO out");
                }
                vcpu.advance_rip(insn_len)?;
            }
            VmExit::IoIn { port, insn_len, .. } => {
                debug!(port = format_args!("{port:#x}"), "ignored IO in");
                vcpu.write_reg(Reg::Rax, 0xff)?;
                vcpu.advance_rip(insn_len)?;
            }
            VmExit::Unknown {
                reason,
                qualification,
            } => {
                warn!(
                    reason,
                    qualification = format_args!("{qualification:#x}"),
                    "unknown VM exit"
                );
                return Ok(RunStats {
                    stop_reason: StopReason::UnknownExit {
                        reason,
                        qualification,
                    },
                    exits,
                });
            }
        }
    }
}

/// Creates a VM with 2 MiB of RAM, loads the tiny hello-world guest, and runs it to completion.
pub fn run_hello_guest<H: Hypervisor, W: Write>(
    hv: &H,
    mode: GuestMode,
    serial_out: &mut W,
) -> Result<RunStats> {
    let mut vm = hv.create_vm()?;
    let mut mem = GuestMemory::new(2 * 1024 * 1024)?;

    // SAFETY: `mem` outlives `vm` in this scope (declared after `vm`, dropped before `vm`?
    // Wait: Rust drops locals in reverse declaration order! Unmap explicitly or drop `vm` first).
    unsafe {
        vm.map_memory(mem.host_ptr(), mem.base_addr(), mem.size(), MemPerm::RWX)?;
    }

    let code = match mode {
        GuestMode::RealMode => build_real_mode_hello(),
        GuestMode::LongMode => {
            setup_identity_page_tables(&mut mem)?;
            build_long_mode_hello()
        }
    };
    mem.write_bytes(GUEST_CODE_ADDR, &code)?;

    let mut vcpu = vm.create_vcpu()?;
    match mode {
        GuestMode::RealMode => vcpu.configure_real_mode()?,
        GuestMode::LongMode => vcpu.configure_long_mode(PML4_ADDR)?,
    }
    vcpu.write_reg(Reg::Rip, GUEST_CODE_ADDR)?;
    vcpu.write_reg(Reg::Rsp, 0x8000)?;

    let stats = run_vcpu_loop(&mut vcpu, serial_out)?;

    drop(vcpu);
    vm.unmap_memory(mem.base_addr(), mem.size())?;
    drop(vm);
    Ok(stats)
}

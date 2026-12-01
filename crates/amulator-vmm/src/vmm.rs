use std::io::Write;
use std::sync::{mpsc, Arc, Mutex};
use std::time::Duration;

use amulator_devices::{
    Bus, Lapic, Pic8259, Pit8254, Uart8250, COM1_IRQ, COM1_PORT, LAPIC_BASE, LAPIC_SIZE, PIT_IRQ,
};
use amulator_hv::{Hypervisor, MemPerm, Reg, Vcpu, Vm, VmExit};
use tracing::{debug, warn};

use crate::boot::{
    load_bzimage, setup_gdt, setup_long_mode_page_tables, write_long_mode_trampoline,
    BOOT_PARAMS_ADDR, GDT_ADDR, GDT_LIMIT, TRAMPOLINE_ADDR,
};
use crate::cpu_emul::{emulate_mmio, handle_cpuid, handle_cr_access, MsrState};
use crate::error::{Result, VmmError};
use crate::guest::{build_long_mode_hello, build_real_mode_hello, GUEST_CODE_ADDR};
use crate::memory::GuestMemory;

pub const DEFAULT_LINUX_RAM_SIZE: usize = 128 * 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GuestMode {
    RealMode,
    LongMode,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StopReason {
    Halted,
    TripleFault,
    UnknownExit { reason: u64, qualification: u64 },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RunStats {
    pub stop_reason: StopReason,
    pub exits: u64,
}

struct PlatformDevices {
    bus: Bus,
    uart: Arc<Mutex<Uart8250>>,
    pic: Arc<Mutex<Pic8259>>,
    pit: Arc<Mutex<Pit8254>>,
    lapic: Arc<Mutex<Lapic>>,
}

impl PlatformDevices {
    fn new(serial_out: Box<dyn Write + Send>) -> Self {
        let mut bus = Bus::new();
        let uart = Arc::new(Mutex::new(Uart8250::new(serial_out)));
        let pic = Arc::new(Mutex::new(Pic8259::new()));
        let pit = Arc::new(Mutex::new(Pit8254::new()));
        let lapic = Arc::new(Mutex::new(Lapic::new()));

        bus.register_pio(COM1_PORT, 8, uart.clone());
        bus.register_pio(0x20, 2, pic.clone());
        bus.register_pio(0xa0, 2, pic.clone());
        bus.register_pio(0x40, 4, pit.clone());
        bus.register_mmio(LAPIC_BASE, LAPIC_SIZE, lapic.clone());

        Self {
            bus,
            uart,
            pic,
            pit,
            lapic,
        }
    }

    fn poll_pending_vector(&self, rx: Option<&mpsc::Receiver<Vec<u8>>>) -> Option<u8> {
        if let Some(rx_chan) = rx {
            while let Ok(bytes) = rx_chan.try_recv() {
                self.uart.lock().unwrap().push_rx(&bytes);
            }
        }

        if self.pit.lock().unwrap().tick() {
            self.pic.lock().unwrap().raise_irq(PIT_IRQ);
        }
        if self.uart.lock().unwrap().irq_pending() {
            self.pic.lock().unwrap().raise_irq(COM1_IRQ);
        }

        if let Some(vec) = self.lapic.lock().unwrap().poll_timer() {
            return Some(vec);
        }
        self.pic.lock().unwrap().next_vector()
    }
}

/// Runs a vCPU loop with full Phase 2 exit handling (PIO, MMIO/EPT, CPUID, MSR, CR, IRQs).
fn run_vcpu_loop<V: Vcpu>(
    vcpu: &mut V,
    mem: &GuestMemory,
    devs: &PlatformDevices,
    rx: Option<&mpsc::Receiver<Vec<u8>>>,
    halt_on_if_zero_only: bool,
) -> Result<RunStats> {
    let mut exits = 0u64;
    let mut msrs = MsrState::new();
    let mut last_ept_gpa: Option<u64> = None;
    let mut ept_streak = 0u32;

    loop {
        if let Some(vec) = devs.poll_pending_vector(rx) {
            if vcpu.is_interrupt_window_open()? {
                vcpu.inject_irq(vec)?;
                vcpu.set_irq_window_exit(false)?;
            } else {
                // Keep vector pending? Re-raise? Since PIC already moved to ISR only on ack,
                // we only request IRQ window here; simpler: poll after IrqWindow.
                vcpu.set_irq_window_exit(true)?;
            }
        }

        let exit = vcpu.run()?;
        exits += 1;
        debug!(exits, ?exit, "vm exit");
        if !matches!(exit, VmExit::EptViolation { .. }) {
            last_ept_gpa = None;
            ept_streak = 0;
        }

        match exit {
            VmExit::Hlt { insn_len } => {
                let rflags = vcpu.read_reg(Reg::Rflags)?;
                let if_set = (rflags & (1 << 9)) != 0;
                if halt_on_if_zero_only && if_set {
                    // Guest is idling with interrupts enabled; wait briefly for timer/UART IRQ.
                    vcpu.advance_rip(insn_len)?;
                    std::thread::sleep(Duration::from_millis(1));
                    continue;
                }
                debug!(exits, "guest executed HLT");
                return Ok(RunStats {
                    stop_reason: StopReason::Halted,
                    exits,
                });
            }
            VmExit::IoOut {
                port,
                size,
                data,
                insn_len,
            } => {
                // Common poweroff / reset ports (i8042/ACPI/QEMU test exit)
                if (port == 0x604 && data == 0x2000) || (port == 0xcf9 && (data & 0x0e) != 0) {
                    return Ok(RunStats {
                        stop_reason: StopReason::Halted,
                        exits,
                    });
                }
                if !devs.bus.pio_write(port, size, data) {
                    debug!(port = format_args!("{port:#x}"), data, "ignored IO out");
                }
                vcpu.advance_rip(insn_len)?;
            }
            VmExit::IoIn {
                port,
                size,
                insn_len,
            } => {
                let val = devs.bus.pio_read(port, size).unwrap_or(0xffff_ffff);
                vcpu.write_reg(Reg::Rax, u64::from(val))?;
                vcpu.advance_rip(insn_len)?;
            }
            VmExit::Cpuid { rax, rcx, insn_len } => {
                handle_cpuid(vcpu, rax, rcx)?;
                vcpu.advance_rip(insn_len)?;
            }
            VmExit::Rdmsr { msr, insn_len } => {
                let val = msrs.read(vcpu, msr)?;
                vcpu.write_reg(Reg::Rax, val & 0xffff_ffff)?;
                vcpu.write_reg(Reg::Rdx, val >> 32)?;
                vcpu.advance_rip(insn_len)?;
            }
            VmExit::Wrmsr { msr, val, insn_len } => {
                msrs.write(vcpu, msr, val)?;
                vcpu.advance_rip(insn_len)?;
            }
            VmExit::CrAccess {
                cr,
                is_write,
                gpr,
                insn_len,
            } => {
                handle_cr_access(vcpu, cr, is_write, gpr)?;
                vcpu.advance_rip(insn_len)?;
            }
            VmExit::EptViolation { gpa, is_write, .. } => {
                if gpa < mem.size() as u64 {
                    if last_ept_gpa == Some(gpa) {
                        ept_streak += 1;
                    } else {
                        last_ept_gpa = Some(gpa);
                        ept_streak = 1;
                    }
                    if ept_streak > 8 {
                        return Err(VmmError::UnmappedGpa(gpa));
                    }
                    // RAM region: HVF populates EPT on first access; re-enter.
                    continue;
                }
                emulate_mmio(vcpu, mem, &devs.bus, gpa, is_write)?;
            }
            VmExit::IrqWindow => {
                vcpu.set_irq_window_exit(false)?;
                if let Some(vec) = devs.poll_pending_vector(rx) {
                    vcpu.inject_irq(vec)?;
                }
            }
            VmExit::TripleFault => {
                let rip = vcpu.read_reg(Reg::Rip).unwrap_or(0);
                let cr0 = vcpu.read_reg(Reg::Cr0).unwrap_or(0);
                let efer = vcpu.read_efer().unwrap_or(0);
                warn!(
                    exits,
                    rip = format_args!("{rip:#x}"),
                    cr0 = format_args!("{cr0:#x}"),
                    efer = format_args!("{efer:#x}"),
                    "guest triple fault"
                );
                return Ok(RunStats {
                    stop_reason: StopReason::TripleFault,
                    exits,
                });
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

struct SharedWriter(Arc<Mutex<Vec<u8>>>);
impl Write for SharedWriter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Runs the Phase 1/2 tiny hello-world guest in either 16-bit real mode or 64-bit long mode.
pub fn run_hello_guest<H: Hypervisor, W: Write>(
    hv: &H,
    mode: GuestMode,
    serial_out: &mut W,
) -> Result<RunStats> {
    let mut vm = hv.create_vm()?;
    let mut mem = GuestMemory::new(2 * 1024 * 1024)?;

    let mut vcpu = vm.create_vcpu()?;
    // SAFETY: `mem` outlives `vcpu` and is explicitly unmapped before drop.
    unsafe {
        vm.map_memory(mem.host_ptr(), mem.base_addr(), mem.size(), MemPerm::RWX)?;
    }

    match mode {
        GuestMode::RealMode => {
            let code = build_real_mode_hello();
            mem.write_bytes(GUEST_CODE_ADDR, &code)?;
            vcpu.configure_real_mode()?;
            vcpu.write_reg(Reg::Rip, GUEST_CODE_ADDR)?;
            vcpu.write_reg(Reg::Rsp, 0x8000)?;
        }
        GuestMode::LongMode => {
            let code = build_long_mode_hello();
            mem.write_bytes(GUEST_CODE_ADDR, &code)?;
            setup_gdt(&mut mem)?;
            let ram_size = mem.size() as u64;
            setup_long_mode_page_tables(&mut mem, ram_size)?;
            write_long_mode_trampoline(&mut mem, GUEST_CODE_ADDR, 0)?;
            vcpu.configure_protected_mode(GDT_ADDR, GDT_LIMIT)?;
            vcpu.write_reg(Reg::Cr3, crate::boot::PML4_ADDR)?;
            vcpu.write_reg(Reg::Rip, TRAMPOLINE_ADDR)?;
            vcpu.write_reg(Reg::Rsp, 0x8000)?;
        }
    }

    let buf = Arc::new(Mutex::new(Vec::new()));
    let devs = PlatformDevices::new(Box::new(SharedWriter(buf.clone())));
    let stats = run_vcpu_loop(&mut vcpu, &mem, &devs, None, false)?;

    serial_out.write_all(&buf.lock().unwrap())?;
    serial_out.flush()?;

    drop(vcpu);
    vm.unmap_memory(mem.base_addr(), mem.size())?;
    drop(vm);
    Ok(stats)
}

/// Boots a Linux `x86_64` `bzImage` with optional `initrd` and `cmdline` to a serial console.
pub fn boot_linux<H: Hypervisor>(
    hv: &H,
    kernel: &[u8],
    initrd: Option<&[u8]>,
    cmdline: &str,
    serial_out: Box<dyn Write + Send>,
    rx: Option<&mpsc::Receiver<Vec<u8>>>,
) -> Result<RunStats> {
    let mut vm = hv.create_vm()?;
    let mut mem = GuestMemory::new(DEFAULT_LINUX_RAM_SIZE)?;

    let mut vcpu = vm.create_vcpu()?;
    // SAFETY: `mem` outlives `vcpu` and is explicitly unmapped before drop.
    unsafe {
        vm.map_memory(mem.host_ptr(), mem.base_addr(), mem.size(), MemPerm::RWX)?;
    }

    let entry_64 = load_bzimage(&mut mem, kernel, initrd, cmdline)?;
    setup_gdt(&mut mem)?;
    let ram_size = mem.size() as u64;
    setup_long_mode_page_tables(&mut mem, ram_size)?;
    write_long_mode_trampoline(&mut mem, entry_64, BOOT_PARAMS_ADDR)?;

    vcpu.configure_protected_mode(GDT_ADDR, GDT_LIMIT)?;
    vcpu.write_reg(Reg::Cr3, crate::boot::PML4_ADDR)?;
    vcpu.write_reg(Reg::Rip, TRAMPOLINE_ADDR)?;
    vcpu.write_reg(Reg::Rsp, 0x8000)?;

    let devs = PlatformDevices::new(serial_out);
    let stats = run_vcpu_loop(&mut vcpu, &mem, &devs, rx, true)?;

    drop(vcpu);
    vm.unmap_memory(mem.base_addr(), mem.size())?;
    drop(vm);
    Ok(stats)
}

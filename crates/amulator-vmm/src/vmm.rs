use std::fs::OpenOptions;
use std::io::Write;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::Duration;

use amulator_devices::{
    set_current_vcpu_id, Bus, CmosRtc, LapicCluster, PciHostBridge, Pic8259, Pit8254, Uart8250,
    COM1_IRQ, COM1_PORT, IA32_TSC_DEADLINE_MSR, LAPIC_BASE, LAPIC_SIZE, PCI_CONFIG_ADDR_PORT,
    PIT_IRQ,
};
use amulator_display::{DisplayInputEvent, DisplaySink};
use amulator_hv::{Hypervisor, MemPerm, Reg, Segment, SegmentReg, Vcpu, Vm, VmExit};
use amulator_net::{NetBackend, PortForward, SlirpBackend};
use amulator_virtio::{
    GpuMode, InputKind, VirtioBlk, VirtioDevice, VirtioGpu, VirtioInput, VirtioMmio, VirtioNet,
    VirtioPci, VirtioRng, VirtioTransport,
};
use tracing::{debug, warn};

use crate::acpi::write_acpi_tables;
use crate::boot::{
    load_bzimage, setup_gdt, setup_long_mode_page_tables, write_long_mode_trampoline,
    BOOT_PARAMS_ADDR, GDT_ADDR, GDT_LIMIT, TRAMPOLINE_ADDR,
};
use crate::cpu_emul::{emulate_mmio, handle_cpuid, handle_cr_access, host_tsc_hz, MsrState};
use crate::error::{Result, VmmError};
use crate::event::{EventLoop, VcpuWakeGate};
use crate::guest::{build_long_mode_hello, build_real_mode_hello, GUEST_CODE_ADDR};
use crate::memory::GuestMemory;

pub const DEFAULT_LINUX_RAM_SIZE: usize = 256 * 1024 * 1024;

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

const VIRTIO_MMIO_BASE: u64 = 0xd000_0000;
const VIRTIO_MMIO_SIZE: u64 = 0x1000;
const VIRTIO_RNG_IRQ: u8 = 5;
const VIRTIO_BLK_ADDR: u64 = 0xd000_1000;
const VIRTIO_BLK_IRQ: u8 = 6;
const VIRTIO_NET_ADDR: u64 = 0xd000_2000;
const VIRTIO_NET_IRQ: u8 = 7;

const VIRTIO_PCI_BAR_BASE: u32 = 0xd100_0000;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TransportKind {
    #[default]
    Mmio,
    Pci,
}

#[derive(Debug, Clone)]
pub struct DiskConfig {
    pub path: PathBuf,
    pub read_only: bool,
}

#[derive(Debug, Clone)]
pub struct BootConfig {
    pub ram_size: usize,
    pub disks: Vec<DiskConfig>,
    pub net_forwards: Vec<PortForward>,
    pub transport: TransportKind,
    pub cpus: u8,
    pub display_width: u32,
    pub display_height: u32,
    pub gpu_mode: GpuMode,
    pub gpu_trace: Option<PathBuf>,
    pub print_stats: bool,
}

impl Default for BootConfig {
    fn default() -> Self {
        Self {
            ram_size: DEFAULT_LINUX_RAM_SIZE,
            disks: Vec::new(),
            net_forwards: Vec::new(),
            transport: TransportKind::Mmio,
            cpus: 1,
            display_width: 1080,
            display_height: 1920,
            gpu_mode: GpuMode::Software,
            gpu_trace: None,
            print_stats: false,
        }
    }
}

struct PlatformDevices {
    bus: Bus,
    uart: Arc<Mutex<Uart8250>>,
    pic: Arc<Mutex<Pic8259>>,
    pit: Arc<Mutex<Pit8254>>,
    lapic: Arc<Mutex<LapicCluster>>,
    pci: Arc<Mutex<PciHostBridge>>,
    virtio_devs: Vec<(u8, Arc<Mutex<dyn VirtioTransport>>)>,
    event_loop: Option<Arc<EventLoop>>,
}

impl PlatformDevices {
    fn new(serial_out: Box<dyn Write + Send>, num_cpus: u8) -> Self {
        let mut bus = Bus::new();
        let uart = Arc::new(Mutex::new(Uart8250::new(serial_out)));
        let pic = Arc::new(Mutex::new(Pic8259::new()));
        let pit = Arc::new(Mutex::new(Pit8254::new()));
        let lapic = Arc::new(Mutex::new(LapicCluster::new(num_cpus)));
        let pci = Arc::new(Mutex::new(PciHostBridge::new()));

        bus.register_pio(COM1_PORT, 8, uart.clone());
        bus.register_pio(0x20, 2, pic.clone());
        bus.register_pio(0xa0, 2, pic.clone());
        bus.register_pio(0x40, 4, pit.clone());
        bus.register_pio(0x61, 1, pit.clone());
        bus.register_pio(0x70, 2, Arc::new(Mutex::new(CmosRtc::new())));
        bus.register_pio(PCI_CONFIG_ADDR_PORT, 8, pci.clone());
        bus.register_mmio(LAPIC_BASE, LAPIC_SIZE, lapic.clone());

        Self {
            bus,
            uart,
            pic,
            pit,
            lapic,
            pci,
            virtio_devs: Vec::new(),
            event_loop: None,
        }
    }

    fn register_virtio_mmio(&mut self, addr: u64, irq: u8, dev: Box<dyn VirtioDevice>) {
        let mmio = Arc::new(Mutex::new(VirtioMmio::new(dev)));
        self.bus.register_mmio(addr, VIRTIO_MMIO_SIZE, mmio.clone());
        self.virtio_devs.push((irq, mmio));
    }

    fn register_virtio_pci(&mut self, slot: u8, bar0: u32, irq: u8, dev: Box<dyn VirtioDevice>) {
        let pci_dev = Arc::new(Mutex::new(VirtioPci::new(dev, bar0, irq)));
        self.pci.lock().unwrap().add_device(slot, pci_dev.clone());
        self.bus
            .register_mmio(u64::from(bar0), VIRTIO_MMIO_SIZE, pci_dev.clone());
        self.virtio_devs.push((irq, pci_dev));
    }

    fn has_pending_irq(&self, vcpu_id: u8, rx: Option<&mpsc::Receiver<Vec<u8>>>) -> bool {
        if vcpu_id == 0 {
            if let Some(rx_chan) = rx {
                while let Ok(bytes) = rx_chan.try_recv() {
                    self.uart.lock().unwrap().push_rx(&bytes);
                }
            }

            if !self.pic.lock().unwrap().is_masked(PIT_IRQ) {
                let mut pit = self.pit.lock().unwrap();
                if pit.tick() {
                    self.pic.lock().unwrap().raise_irq(PIT_IRQ);
                    if let Some(ref el) = self.event_loop {
                        el.schedule_pit_timer(Some(pit.period_ns()));
                    }
                }
            }
            if self.uart.lock().unwrap().irq_pending() {
                self.pic.lock().unwrap().raise_irq(COM1_IRQ);
            }
            for (irq, dev) in &self.virtio_devs {
                if dev.lock().unwrap().poll_irq() {
                    self.pic.lock().unwrap().raise_irq(*irq);
                }
            }

            self.lapic.lock().unwrap().has_pending(0) || self.pic.lock().unwrap().has_pending()
        } else {
            self.lapic.lock().unwrap().has_pending(vcpu_id)
        }
    }

    fn take_pending_vector(&self, vcpu_id: u8) -> Option<u8> {
        if let Some(vec) = self.lapic.lock().unwrap().poll_vector(vcpu_id) {
            return Some(vec);
        }
        if vcpu_id == 0 {
            self.pic.lock().unwrap().next_vector()
        } else {
            None
        }
    }
}

#[derive(Default)]
struct ExitStats {
    total: u64,
    hlt: u64,
    irq_win: u64,
    ept: u64,
    io: u64,
    msr: u64,
    cpuid: u64,
    cr: u64,
    other: u64,
}

impl ExitStats {
    fn record(&mut self, exit: &VmExit) {
        self.total += 1;
        match exit {
            VmExit::Hlt { .. } => self.hlt += 1,
            VmExit::IrqWindow => self.irq_win += 1,
            VmExit::EptViolation { .. } => self.ept += 1,
            VmExit::IoIn { .. } | VmExit::IoOut { .. } => self.io += 1,
            VmExit::Rdmsr { .. } | VmExit::Wrmsr { .. } => self.msr += 1,
            VmExit::Cpuid { .. } => self.cpuid += 1,
            VmExit::CrAccess { .. } => self.cr += 1,
            _ => self.other += 1,
        }
    }

    fn flush_if_due(&mut self, vcpu_id: u8, last: &mut std::time::Instant) {
        let elapsed = last.elapsed();
        if elapsed < Duration::from_secs(5) {
            return;
        }
        let s = elapsed.as_secs_f64();
        eprintln!(
            "[stats vcpu={vcpu_id}] total={:.0}/s hlt={:.0}/s irq_win={:.0}/s ept={:.0}/s io={:.0}/s msr={:.0}/s cpuid={:.0}/s cr={:.0}/s other={:.0}/s",
            self.total as f64 / s,
            self.hlt as f64 / s,
            self.irq_win as f64 / s,
            self.ept as f64 / s,
            self.io as f64 / s,
            self.msr as f64 / s,
            self.cpuid as f64 / s,
            self.cr as f64 / s,
            self.other as f64 / s,
        );
        *self = Self::default();
        *last = std::time::Instant::now();
    }
}

/// Runs a vCPU loop with full Phase 2/3/3b exit handling (PIO, MMIO/EPT, CPUID, MSR, CR, IRQs).
#[allow(clippy::too_many_arguments)]
fn run_vcpu_loop<V: Vcpu>(
    vcpu: &mut V,
    mem: &GuestMemory,
    devs: &PlatformDevices,
    rx: Option<&mpsc::Receiver<Vec<u8>>>,
    wake_gate: Option<&VcpuWakeGate>,
    halt_on_if_zero_only: bool,
    vcpu_id: u8,
    num_cpus: u8,
    shutdown: &AtomicBool,
    print_stats: bool,
) -> Result<RunStats> {
    set_current_vcpu_id(vcpu_id);
    let mut exits = 0u64;
    let mut msrs = MsrState::new();
    let mut last_ept_gpa: Option<u64> = None;
    let mut ept_streak = 0u32;
    let mut exit_stats = ExitStats::default();
    let mut last_stats = std::time::Instant::now();

    loop {
        if shutdown.load(Ordering::Acquire) {
            return Ok(RunStats {
                stop_reason: StopReason::Halted,
                exits,
            });
        }
        if devs.has_pending_irq(vcpu_id, rx) {
            if vcpu.is_interrupt_window_open()? {
                if let Some(vec) = devs.take_pending_vector(vcpu_id) {
                    vcpu.inject_irq(vec)?;
                }
                vcpu.set_irq_window_exit(false)?;
            } else {
                vcpu.set_irq_window_exit(true)?;
            }
        }

        let exit = vcpu.run()?;
        exits += 1;
        if print_stats {
            exit_stats.record(&exit);
            exit_stats.flush_if_due(vcpu_id, &mut last_stats);
        }
        debug!(vcpu_id, exits, ?exit, "vm exit");
        if !matches!(exit, VmExit::EptViolation { .. }) {
            last_ept_gpa = None;
            ept_streak = 0;
        }

        match exit {
            VmExit::Hlt { insn_len } => {
                let rflags = vcpu.read_reg(Reg::Rflags)?;
                let if_set = (rflags & (1 << 9)) != 0;
                if halt_on_if_zero_only && if_set {
                    vcpu.advance_rip(insn_len)?;
                    if !devs.has_pending_irq(vcpu_id, rx) && !shutdown.load(Ordering::Acquire) {
                        if let Some(gate) = wake_gate {
                            gate.wait_vcpu(vcpu_id);
                        } else {
                            std::thread::sleep(Duration::from_millis(10));
                        }
                    }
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
                // ACPI PM1a_CNT poweroff (SLP_EN = bit 13, e.g. SLP_TYP=5 -> 0x3400 or 0x2000)
                // and reset ports (0xCF9 0x06/0x0E, keyboard controller 0x64 0xFE).
                if (port == 0x604 && (data & 0x2000) != 0)
                    || (port == 0xcf9 && (data & 0x06) != 0)
                    || (port == 0x64 && data == 0xfe)
                {
                    return Ok(RunStats {
                        stop_reason: StopReason::Halted,
                        exits,
                    });
                }
                if !devs.bus.pio_write(port, size, data) {
                    debug!(port = format_args!("{port:#x}"), data, "ignored IO out");
                }
                if matches!(port, 0x21 | 0x40 | 0x43) {
                    if let Some(ref el) = devs.event_loop {
                        if devs.pic.lock().unwrap().is_masked(PIT_IRQ) {
                            el.schedule_pit_timer(None);
                        } else {
                            el.schedule_pit_timer(Some(devs.pit.lock().unwrap().period_ns()));
                        }
                    }
                }
                vcpu.advance_rip(insn_len)?;
            }
            VmExit::IoIn {
                port,
                size,
                insn_len,
            } => {
                let val = if (0x600..=0x605).contains(&port) {
                    0
                } else {
                    devs.bus.pio_read(port, size).unwrap_or(0xffff_ffff)
                };
                vcpu.write_reg(Reg::Rax, u64::from(val))?;
                vcpu.advance_rip(insn_len)?;
            }
            VmExit::Cpuid { rax, rcx, insn_len } => {
                handle_cpuid(vcpu, rax, rcx, vcpu_id, num_cpus)?;
                vcpu.advance_rip(insn_len)?;
            }
            VmExit::Rdmsr { msr, insn_len } => {
                let val = if msr == IA32_TSC_DEADLINE_MSR {
                    devs.lapic.lock().unwrap().read_tsc_deadline(vcpu_id)
                } else {
                    msrs.read(vcpu, msr)?
                };
                vcpu.write_reg(Reg::Rax, val & 0xffff_ffff)?;
                vcpu.write_reg(Reg::Rdx, val >> 32)?;
                vcpu.advance_rip(insn_len)?;
            }
            VmExit::Wrmsr { msr, val, insn_len } => {
                if msr == IA32_TSC_DEADLINE_MSR {
                    // SAFETY: RDTSC is unprivileged and `VMCS_CTRL_TSC_OFFSET` is 0.
                    let now_tsc = unsafe { core::arch::x86_64::_rdtsc() };
                    devs.lapic
                        .lock()
                        .unwrap()
                        .write_tsc_deadline(vcpu_id, val, now_tsc);
                } else {
                    msrs.write(vcpu, msr, val)?;
                }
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
    let devs = PlatformDevices::new(Box::new(SharedWriter(buf.clone())), 1);
    let shutdown = AtomicBool::new(false);
    let stats = run_vcpu_loop(
        &mut vcpu, &mem, &devs, None, None, false, 0, 1, &shutdown, false,
    )?;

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
    boot_linux_with_config(
        hv,
        kernel,
        initrd,
        cmdline,
        &BootConfig::default(),
        serial_out,
        rx,
    )
}

#[allow(clippy::too_many_arguments)]
pub fn boot_linux_with_config<H: Hypervisor>(
    hv: &H,
    kernel: &[u8],
    initrd: Option<&[u8]>,
    cmdline: &str,
    config: &BootConfig,
    serial_out: Box<dyn Write + Send>,
    rx: Option<&mpsc::Receiver<Vec<u8>>>,
) -> Result<RunStats> {
    boot_linux_with_display(
        hv, kernel, initrd, cmdline, config, serial_out, rx, None, None,
    )
}

#[allow(clippy::too_many_arguments)]
pub fn boot_linux_with_display<H: Hypervisor>(
    hv: &H,
    kernel: &[u8],
    initrd: Option<&[u8]>,
    cmdline: &str,
    config: &BootConfig,
    serial_out: Box<dyn Write + Send>,
    rx: Option<&mpsc::Receiver<Vec<u8>>>,
    display_sink: Option<Arc<dyn DisplaySink>>,
    input_rx: Option<mpsc::Receiver<DisplayInputEvent>>,
) -> Result<RunStats> {
    let mut vm = hv.create_vm()?;
    let mut mem = GuestMemory::new(config.ram_size)?;

    let mut vcpu = vm.create_vcpu()?;
    // SAFETY: `mem` outlives `vcpu` and is explicitly unmapped before drop.
    unsafe {
        vm.map_memory(mem.host_ptr(), mem.base_addr(), mem.size(), MemPerm::RWX)?;
    }

    let mut full_cmdline = cmdline.to_string();
    if config.transport == TransportKind::Mmio && !cmdline.contains("virtio_mmio.device=") {
        full_cmdline.push_str(&format!(
            " virtio_mmio.device=4K@0x{VIRTIO_MMIO_BASE:x}:{VIRTIO_RNG_IRQ}"
        ));
        full_cmdline.push_str(&format!(
            " virtio_mmio.device=4K@0x{VIRTIO_NET_ADDR:x}:{VIRTIO_NET_IRQ}"
        ));
        for idx in 0..config.disks.len() {
            let addr = VIRTIO_BLK_ADDR + (idx as u64 + 2) * 0x1000;
            let irq = if idx == 0 {
                VIRTIO_BLK_IRQ
            } else {
                10 + (idx as u8 - 1)
            };
            full_cmdline.push_str(&format!(" virtio_mmio.device=4K@0x{addr:x}:{irq}"));
        }
        if display_sink.is_some() {
            let base = VIRTIO_BLK_ADDR + (config.disks.len() as u64 + 2) * 0x1000;
            full_cmdline.push_str(&format!(" virtio_mmio.device=4K@0x{base:x}:12"));
            full_cmdline.push_str(&format!(" virtio_mmio.device=4K@0x{:x}:14", base + 0x1000));
            full_cmdline.push_str(&format!(" virtio_mmio.device=4K@0x{:x}:15", base + 0x2000));
        }
    }

    let num_cpus = config.cpus.max(1);
    let entry_32 = load_bzimage(&mut mem, kernel, initrd, &full_cmdline)?;
    setup_gdt(&mut mem)?;
    write_acpi_tables(&mut mem, num_cpus)?;

    // Linux 32-bit boot protocol: flat 32-bit segments, paging off, ESI = boot_params.
    vcpu.configure_protected_mode(GDT_ADDR, GDT_LIMIT)?;
    vcpu.write_reg(Reg::Rip, entry_32)?;
    vcpu.write_reg(Reg::Rsi, BOOT_PARAMS_ADDR)?;
    vcpu.write_reg(Reg::Rbp, 0)?;
    vcpu.write_reg(Reg::Rdi, 0)?;
    vcpu.write_reg(Reg::Rbx, 0)?;
    vcpu.write_reg(Reg::Rsp, 0x8000)?;

    let wake_gate = Arc::new(VcpuWakeGate::new(num_cpus));
    wake_gate.register_vcpu(0, vcpu.interrupt_handle());
    let event_loop = Arc::new(EventLoop::start(wake_gate.clone()).map_err(VmmError::Alloc)?);
    let waker_fn: Arc<dyn Fn() + Send + Sync> = {
        let gate = wake_gate.clone();
        Arc::new(move || gate.wake())
    };
    let vcpu_waker_fn: amulator_devices::lapic::VcpuWaker = {
        let gate = wake_gate.clone();
        Arc::new(move |id| gate.wake_vcpu(id))
    };
    let timer_armer_fn: amulator_devices::lapic::TimerArmer = {
        let el = event_loop.clone();
        Arc::new(move |id, delay_ns| el.schedule_lapic_timer(id, delay_ns))
    };

    let mut devs = PlatformDevices::new(serial_out, num_cpus);
    devs.event_loop = Some(event_loop);
    {
        let mut lapic = devs.lapic.lock().unwrap();
        lapic.set_tsc_hz(host_tsc_hz());
        lapic.set_vcpu_waker(vcpu_waker_fn);
        lapic.set_timer_armer(timer_armer_fn);
    }
    let mut register_virtio =
        |slot: u8, mmio_addr: u64, bar0: u32, irq: u8, dev: Box<dyn VirtioDevice>| match config
            .transport
        {
            TransportKind::Mmio => devs.register_virtio_mmio(mmio_addr, irq, dev),
            TransportKind::Pci => devs.register_virtio_pci(slot, bar0, irq, dev),
        };

    register_virtio(
        1,
        VIRTIO_MMIO_BASE,
        VIRTIO_PCI_BAR_BASE,
        VIRTIO_RNG_IRQ,
        Box::new(VirtioRng::new(mem.mmap())),
    );
    let net_backend: Box<dyn NetBackend> = match SlirpBackend::new(&config.net_forwards) {
        Ok(mut slirp) => {
            slirp.set_rx_waker(waker_fn.clone());
            Box::new(slirp)
        }
        Err(err) => {
            warn!(?err, "libslirp init failed, falling back to loopback");
            Box::new(amulator_net::LoopbackBackend::new())
        }
    };
    register_virtio(
        2,
        VIRTIO_NET_ADDR,
        VIRTIO_PCI_BAR_BASE + 0x1000,
        VIRTIO_NET_IRQ,
        Box::new(VirtioNet::new(mem.mmap(), net_backend)),
    );
    for (idx, disk) in config.disks.iter().enumerate() {
        let file = OpenOptions::new()
            .read(true)
            .write(!disk.read_only)
            .open(&disk.path)
            .map_err(VmmError::Alloc)?;
        let blk = VirtioBlk::new(mem.mmap(), file, disk.read_only).map_err(VmmError::Alloc)?;
        blk.set_waker(waker_fn.clone());
        let mmio_addr = VIRTIO_BLK_ADDR + (idx as u64 + 2) * 0x1000;
        let bar0 = VIRTIO_PCI_BAR_BASE + (idx as u32 + 2) * 0x1000;
        let irq = if idx == 0 {
            VIRTIO_BLK_IRQ
        } else {
            10 + (idx as u8 - 1)
        };
        register_virtio(3 + idx as u8, mmio_addr, bar0, irq, Box::new(blk));
    }

    if let Some(sink) = display_sink {
        let base_slot = 3 + config.disks.len() as u8;
        let base_mmio = VIRTIO_BLK_ADDR + (config.disks.len() as u64 + 2) * 0x1000;
        let base_bar = VIRTIO_PCI_BAR_BASE + (config.disks.len() as u32 + 2) * 0x1000;
        register_virtio(
            base_slot,
            base_mmio,
            base_bar,
            12,
            Box::new(VirtioGpu::new_with_options(
                mem.mmap(),
                config.display_width,
                config.display_height,
                sink,
                config.gpu_mode,
                Some(waker_fn.clone()),
                config.gpu_trace.as_deref(),
            )),
        );
        let kbd = VirtioInput::new(mem.mmap(), InputKind::Keyboard);
        let tablet = VirtioInput::new(mem.mmap(), InputKind::Tablet);
        if let Some(rx_ev) = input_rx {
            let kbd_h = kbd.event_handle(waker_fn.clone());
            let tab_h = tablet.event_handle(waker_fn.clone());
            std::thread::Builder::new()
                .name("amulator-input".to_string())
                .spawn(move || {
                    while let Ok(ev) = rx_ev.recv() {
                        kbd_h.push(ev);
                        tab_h.push(ev);
                    }
                })
                .map_err(VmmError::Alloc)?;
        }
        register_virtio(
            base_slot + 1,
            base_mmio + 0x1000,
            base_bar + 0x1000,
            14,
            Box::new(kbd),
        );
        register_virtio(
            base_slot + 2,
            base_mmio + 0x2000,
            base_bar + 0x2000,
            15,
            Box::new(tablet),
        );
    }

    let print_stats = config.print_stats;
    let vm = Mutex::new(vm);
    let shutdown = AtomicBool::new(false);
    let stats = std::thread::scope(|scope| {
        for ap_id in 1..num_cpus {
            let vm_ref = &vm;
            let mem_ref = &mem;
            let devs_ref = &devs;
            let gate_ref = &wake_gate;
            let shut_ref = &shutdown;
            let _ = std::thread::Builder::new()
                .name(format!("vcpu-{ap_id}"))
                .spawn_scoped(scope, move || {
                    set_current_vcpu_id(ap_id);
                    let sipi_vec = loop {
                        if shut_ref.load(Ordering::Acquire) {
                            return;
                        }
                        if let Some(vec) = devs_ref.lapic.lock().unwrap().take_sipi(ap_id) {
                            break vec;
                        }
                        gate_ref.wait_vcpu(ap_id);
                    };
                    let Ok(mut ap_vcpu) = vm_ref.lock().unwrap().create_vcpu() else {
                        return;
                    };
                    if ap_vcpu.configure_real_mode().is_err() {
                        return;
                    }
                    let cs = SegmentReg {
                        selector: u16::from(sipi_vec) << 8,
                        base: u64::from(sipi_vec) << 12,
                        limit: 0xffff,
                        access_rights: 0x9b,
                    };
                    let _ = ap_vcpu.set_segment(Segment::Cs, cs);
                    let _ = ap_vcpu.write_reg(Reg::Rip, 0);
                    gate_ref.register_vcpu(ap_id, ap_vcpu.interrupt_handle());
                    let _ = run_vcpu_loop(
                        &mut ap_vcpu,
                        mem_ref,
                        devs_ref,
                        None,
                        Some(gate_ref),
                        true,
                        ap_id,
                        num_cpus,
                        shut_ref,
                        print_stats,
                    );
                });
        }

        let res = run_vcpu_loop(
            &mut vcpu,
            &mem,
            &devs,
            rx,
            Some(&wake_gate),
            true,
            0,
            num_cpus,
            &shutdown,
            print_stats,
        );
        shutdown.store(true, Ordering::Release);
        wake_gate.wake();
        res
    })?;

    drop(vcpu);
    vm.into_inner()
        .unwrap()
        .unmap_memory(mem.base_addr(), mem.size())?;
    Ok(stats)
}

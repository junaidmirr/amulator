use std::fs::OpenOptions;
use std::io::{BufReader, Write};
#[cfg(unix)]
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{mpsc, Arc, Condvar, Mutex};
use std::time::Duration;

use amulator_audio::{
    Ac97Pci, HostAudio, AC97_DEFAULT_NABM_BASE, AC97_DEFAULT_NAM_BASE, AC97_NABM_BAR_SIZE,
    AC97_NAM_BAR_SIZE,
};
use amulator_devices::snapshot::{
    decode_container, encode_container, OwnedSection, Snapshot, SnapshotError, SnapshotReader,
    SnapshotWriter, FLAG_ZSTD_RAM,
};
use amulator_devices::{
    set_current_vcpu_id, Bus, CmosRtc, IoApic, LapicCluster, PciHostBridge, Pic8259, Pit8254,
    Uart8250, COM1_IRQ, COM1_PORT, IA32_TSC_DEADLINE_MSR, IOAPIC_BASE, IOAPIC_SIZE, LAPIC_BASE,
    LAPIC_SIZE, PCI_CONFIG_ADDR_PORT, PIT_IRQ,
};
use amulator_display::{DisplayInputEvent, DisplaySink};
use amulator_hv::{Hypervisor, MemPerm, Reg, Segment, SegmentReg, Vcpu, VcpuSnapshot, Vm, VmExit};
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
use crate::snapshot::{
    clone_or_copy_disk, decode_disk_meta, decode_net_meta, decode_vcpus, decode_vmm_meta,
    encode_disk_meta, encode_net_meta, encode_vcpus, encode_vmm_meta, restore_sparse_ram,
    save_sparse_ram, sha256_file_cached, DiskSnapMeta, VmmSnapMeta,
};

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
    pub control_socket: Option<PathBuf>,
    pub restore_from: Option<PathBuf>,
    pub verify_images: bool,
    pub enable_mic: bool,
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
            control_socket: None,
            restore_from: None,
            verify_images: false,
            enable_mic: false,
        }
    }
}

struct PlatformDevices {
    bus: Bus,
    uart: Arc<Mutex<Uart8250>>,
    pic: Arc<Mutex<Pic8259>>,
    pit: Arc<Mutex<Pit8254>>,
    cmos: Arc<Mutex<CmosRtc>>,
    lapic: Arc<Mutex<LapicCluster>>,
    ioapic: Arc<Mutex<IoApic>>,
    pci: Arc<Mutex<PciHostBridge>>,
    virtio_devs: Vec<(u8, Arc<Mutex<dyn VirtioTransport>>)>,
    ac97: Option<Arc<Mutex<Ac97Pci>>>,
    audio_host: Option<Arc<HostAudio>>,
    event_loop: Option<Arc<EventLoop>>,
}

impl PlatformDevices {
    fn new(serial_out: Box<dyn Write + Send>, num_cpus: u8) -> Self {
        let mut bus = Bus::new();
        let uart = Arc::new(Mutex::new(Uart8250::new(serial_out)));
        let pic = Arc::new(Mutex::new(Pic8259::new()));
        let pit = Arc::new(Mutex::new(Pit8254::new()));
        let cmos = Arc::new(Mutex::new(CmosRtc::new()));
        let lapic = Arc::new(Mutex::new(LapicCluster::new(num_cpus)));
        let ioapic = Arc::new(Mutex::new(IoApic::new()));
        let pci = Arc::new(Mutex::new(PciHostBridge::new()));

        bus.register_pio(COM1_PORT, 8, uart.clone());
        bus.register_pio(0x20, 2, pic.clone());
        bus.register_pio(0xa0, 2, pic.clone());
        bus.register_pio(0x40, 4, pit.clone());
        bus.register_pio(0x61, 1, pit.clone());
        bus.register_pio(0x70, 2, cmos.clone());
        bus.register_pio(PCI_CONFIG_ADDR_PORT, 8, pci.clone());
        bus.register_mmio(LAPIC_BASE, LAPIC_SIZE, lapic.clone());
        bus.register_mmio(IOAPIC_BASE, IOAPIC_SIZE, ioapic.clone());

        Self {
            bus,
            uart,
            pic,
            pit,
            cmos,
            lapic,
            ioapic,
            pci,
            virtio_devs: Vec::new(),
            ac97: None,
            audio_host: None,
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

    fn set_isa_irq(&self, irq: u8, level: bool) {
        let gsi = if irq == PIT_IRQ { 2 } else { irq };
        let mut ioapic = self.ioapic.lock().unwrap();
        if !ioapic.is_masked(gsi) {
            if let Some((addr, data)) = ioapic.set_irq(gsi, level) {
                drop(ioapic);
                self.lapic.lock().unwrap().inject_msi(addr, data);
            }
        } else if level {
            drop(ioapic);
            self.pic.lock().unwrap().raise_irq(irq);
        }
    }

    fn raise_isa_irq(&self, irq: u8) {
        self.set_isa_irq(irq, false);
        self.set_isa_irq(irq, true);
    }

    fn has_pending_irq(&self, vcpu_id: u8, rx: Option<&mpsc::Receiver<Vec<u8>>>) -> bool {
        let eois = self.lapic.lock().unwrap().drain_eois();
        if !eois.is_empty() {
            let mut msgs = Vec::new();
            {
                let mut ioapic = self.ioapic.lock().unwrap();
                for vec in eois {
                    msgs.extend(ioapic.eoi(vec));
                }
            }
            if !msgs.is_empty() {
                let mut lapic = self.lapic.lock().unwrap();
                for (addr, data) in msgs {
                    lapic.inject_msi(addr, data);
                }
            }
        }
        for (irq, dev) in &self.virtio_devs {
            let mut guard = dev.lock().unwrap();
            if let Some(msgs) = guard.poll_msix() {
                drop(guard);
                if !msgs.is_empty() {
                    let mut lapic = self.lapic.lock().unwrap();
                    for (addr, data) in msgs {
                        lapic.inject_msi(addr, data);
                    }
                }
            } else if vcpu_id == 0 {
                let level = guard.poll_irq();
                drop(guard);
                self.set_isa_irq(*irq, level);
            }
        }
        if vcpu_id == 0 {
            if let Some(rx_chan) = rx {
                while let Ok(bytes) = rx_chan.try_recv() {
                    self.uart.lock().unwrap().push_rx(&bytes);
                }
            }

            let pit_unmasked = !self.pic.lock().unwrap().is_masked(PIT_IRQ)
                || !self.ioapic.lock().unwrap().is_masked(2);
            if pit_unmasked {
                let mut pit = self.pit.lock().unwrap();
                if pit.tick() {
                    let period = pit.period_ns();
                    drop(pit);
                    self.raise_isa_irq(PIT_IRQ);
                    if let Some(ref el) = self.event_loop {
                        el.schedule_pit_timer(Some(period));
                    }
                }
            }
            let uart_irq = self.uart.lock().unwrap().irq_pending();
            self.set_isa_irq(COM1_IRQ, uart_irq);
            if let Some(ref ac97) = self.ac97 {
                if let Some(irq) = ac97.lock().unwrap().poll_irq() {
                    self.raise_isa_irq(irq);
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
    control: Option<&VmmControl>,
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
        if let Some(ctrl) = control {
            if ctrl.paused.load(Ordering::Acquire) {
                ctrl.park_vcpu(vcpu_id, vcpu, shutdown);
                if shutdown.load(Ordering::Acquire) {
                    return Ok(RunStats {
                        stop_reason: StopReason::Halted,
                        exits,
                    });
                }
            }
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
                eprintln!(
                    "[vmm] vcpu {vcpu_id} halted: guest executed HLT with IF=0 (exits={exits})"
                );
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
                    eprintln!("[vmm] vcpu {vcpu_id} shutdown via IO port {port:#x} data={data:#x} (exits={exits})");
                    shutdown.store(true, Ordering::Release);
                    if let Some(g) = wake_gate {
                        g.wake();
                    }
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
                    let now_tsc = vcpu.read_guest_tsc()?;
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
                if mem.is_ram_gpa(gpa) {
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
        for (ptr, gpa, len) in mem.regions() {
            vm.map_memory(ptr, gpa, len, MemPerm::RWX)?;
        }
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
        &mut vcpu, &mem, &devs, None, None, false, 0, 1, &shutdown, false, None,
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
    let restore_t0 = std::time::Instant::now();
    let mut effective_config = config.clone();
    let loaded_snap = if let Some(ref snap_dir) = config.restore_from {
        Some(load_snapshot_metadata(snap_dir, &mut effective_config)?)
    } else {
        None
    };
    let meta_ms = restore_t0.elapsed().as_secs_f64() * 1000.0;

    let mut vm = hv.create_vm()?;
    let mut mem = GuestMemory::new(effective_config.ram_size)?;
    let ram_t0 = std::time::Instant::now();
    if let Some(ref snap) = loaded_snap {
        restore_sparse_ram(&mem, &snap.dir, snap.use_zstd)?;
    }
    let ram_ms = ram_t0.elapsed().as_secs_f64() * 1000.0;

    let mut vcpu = vm.create_vcpu()?;
    // SAFETY: `mem` outlives `vcpu` and is explicitly unmapped before drop.
    unsafe {
        for (ptr, gpa, len) in mem.regions() {
            vm.map_memory(ptr, gpa, len, MemPerm::RWX)?;
        }
    }

    let num_cpus = effective_config.cpus.max(1);
    if loaded_snap.is_none() {
        let mut full_cmdline = cmdline.to_string();
        if effective_config.transport == TransportKind::Mmio
            && !cmdline.contains("virtio_mmio.device=")
        {
            full_cmdline.push_str(&format!(
                " virtio_mmio.device=4K@0x{VIRTIO_MMIO_BASE:x}:{VIRTIO_RNG_IRQ}"
            ));
            full_cmdline.push_str(&format!(
                " virtio_mmio.device=4K@0x{VIRTIO_NET_ADDR:x}:{VIRTIO_NET_IRQ}"
            ));
            for idx in 0..effective_config.disks.len() {
                let addr = VIRTIO_BLK_ADDR + (idx as u64 + 2) * 0x1000;
                let irq = if idx == 0 {
                    VIRTIO_BLK_IRQ
                } else {
                    10 + (idx as u8 - 1)
                };
                full_cmdline.push_str(&format!(" virtio_mmio.device=4K@0x{addr:x}:{irq}"));
            }
            if display_sink.is_some() {
                let base = VIRTIO_BLK_ADDR + (effective_config.disks.len() as u64 + 2) * 0x1000;
                full_cmdline.push_str(&format!(" virtio_mmio.device=4K@0x{base:x}:12"));
                full_cmdline.push_str(&format!(" virtio_mmio.device=4K@0x{:x}:14", base + 0x1000));
                full_cmdline.push_str(&format!(" virtio_mmio.device=4K@0x{:x}:15", base + 0x2000));
            }
        }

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
    }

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
        |slot: u8, mmio_addr: u64, bar0: u32, irq: u8, dev: Box<dyn VirtioDevice>| {
            match effective_config.transport {
                TransportKind::Mmio => devs.register_virtio_mmio(mmio_addr, irq, dev),
                TransportKind::Pci => devs.register_virtio_pci(slot, bar0, irq, dev),
            }
        };

    register_virtio(
        1,
        VIRTIO_MMIO_BASE,
        VIRTIO_PCI_BAR_BASE,
        VIRTIO_RNG_IRQ,
        Box::new(VirtioRng::new(mem.mmap())),
    );
    let net_backend: Box<dyn NetBackend> = match SlirpBackend::new(&effective_config.net_forwards) {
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
    for (idx, disk) in effective_config.disks.iter().enumerate() {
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

    let host_audio = if effective_config.transport == TransportKind::Pci {
        Some(HostAudio::open(effective_config.enable_mic))
    } else {
        None
    };

    let sink_for_recover = display_sink.clone();
    let sink_for_ctrl = display_sink.clone();
    let mut kbd_ctrl_handle = None;
    let mut gpu_ctrl_rotate = None;
    if let Some(sink) = display_sink {
        let base_slot = 3 + effective_config.disks.len() as u8;
        let base_mmio = VIRTIO_BLK_ADDR + (effective_config.disks.len() as u64 + 2) * 0x1000;
        let base_bar = VIRTIO_PCI_BAR_BASE + (effective_config.disks.len() as u32 + 2) * 0x1000;
        let gpu = VirtioGpu::new_with_options(
            mem.mmap(),
            effective_config.display_width,
            effective_config.display_height,
            sink,
            effective_config.gpu_mode,
            Some(waker_fn.clone()),
            effective_config.gpu_trace.as_deref(),
        );
        let gpu_rotate = gpu.rotate_handle();
        gpu_ctrl_rotate = Some(gpu_rotate.clone());
        register_virtio(base_slot, base_mmio, base_bar, 12, Box::new(gpu));
        let kbd = VirtioInput::new(mem.mmap(), InputKind::Keyboard);
        let kbd_h = kbd.event_handle(waker_fn.clone());
        kbd_ctrl_handle = Some(kbd_h.clone());
        let tablet = VirtioInput::new(mem.mmap(), InputKind::Tablet);
        let multitouch = VirtioInput::new(mem.mmap(), InputKind::MultiTouch);
        if let Some(rx_ev) = input_rx {
            let tab_h = tablet.event_handle(waker_fn.clone());
            let mt_h = multitouch.event_handle(waker_fn.clone());
            let audio_h = host_audio.clone();
            std::thread::Builder::new()
                .name("amulator-input".to_string())
                .spawn(move || {
                    while let Ok(ev) = rx_ev.recv() {
                        match ev {
                            DisplayInputEvent::Key { .. } => kbd_h.push(ev),
                            DisplayInputEvent::Touch { .. } => mt_h.push(ev),
                            DisplayInputEvent::Rotate { .. } => gpu_rotate.trigger(),
                            DisplayInputEvent::ToggleMute => {
                                if let Some(ref ha) = audio_h {
                                    ha.toggle_mute();
                                }
                            }
                            DisplayInputEvent::PointerMove { .. }
                            | DisplayInputEvent::PointerButton { .. } => {
                                // Keep tablet as fallback when multitouch isn't handling Touch events.
                                let _ = &tab_h;
                            }
                            DisplayInputEvent::Power
                            | DisplayInputEvent::PowerLongPress
                            | DisplayInputEvent::Recents
                            | DisplayInputEvent::PasteClipboard
                            | DisplayInputEvent::DropFile(_)
                            | DisplayInputEvent::SaveSettings(_)
                            | DisplayInputEvent::Screenshot
                            | DisplayInputEvent::SaveSnapshot
                            | DisplayInputEvent::CopyDiagnostics
                            | DisplayInputEvent::Battery { .. }
                            | DisplayInputEvent::Location { .. }
                            | DisplayInputEvent::RestartEmulator => {}
                        }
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
        register_virtio(
            base_slot + 4, // slot 8 is reserved for AC97 PCI
            base_mmio + 0x3000,
            base_bar + 0x3000,
            9,
            Box::new(multitouch),
        );
    }

    if let Some(ha) = host_audio {
        let ac97 = Arc::new(Mutex::new(Ac97Pci::new(
            mem.mmap(),
            ha.clone(),
            AC97_DEFAULT_NAM_BASE,
            AC97_DEFAULT_NABM_BASE,
            11,
            Some(waker_fn.clone()),
        )));
        devs.pci.lock().unwrap().add_device(8, ac97.clone());
        devs.bus
            .register_pio(AC97_DEFAULT_NAM_BASE, AC97_NAM_BAR_SIZE, ac97.clone());
        devs.bus
            .register_pio(AC97_DEFAULT_NABM_BASE, AC97_NABM_BAR_SIZE, ac97.clone());
        devs.ac97 = Some(ac97);
        devs.audio_host = Some(ha);
    }

    if let Some(ref snap) = loaded_snap {
        let dev_t0 = std::time::Instant::now();
        apply_loaded_snapshot(&devs, snap)?;
        vcpu.restore_state(&snap.vcpu_snaps[0])?;
        let dev_ms = dev_t0.elapsed().as_secs_f64() * 1000.0;
        let total_ms = restore_t0.elapsed().as_secs_f64() * 1000.0;
        eprintln!(
            "[restore] meta={meta_ms:.1}ms (sha256={:.1}ms clone={:.1}ms) ram={ram_ms:.1}ms dev_vcpu={dev_ms:.1}ms total_pre_run={total_ms:.1}ms",
            snap.sha256_ms, snap.clone_ms
        );
    }

    let print_stats = effective_config.print_stats;
    let vm = Mutex::new(vm);
    let shutdown = AtomicBool::new(false);
    let control = VmmControl::new(num_cpus);
    let control_socket = effective_config.control_socket.clone();
    let snap_vcpus = loaded_snap.as_ref().map(|s| s.vcpu_snaps.clone());

    if loaded_snap.is_some() && effective_config.gpu_mode == GpuMode::Virgl {
        if let Some(ref sink) = sink_for_recover {
            sink.set_status_banner("restoring graphics...");
        }
    }

    let stats = std::thread::scope(|scope| {
        if loaded_snap.is_some() && effective_config.gpu_mode == GpuMode::Virgl {
            if let Some(adb_port) = effective_config
                .net_forwards
                .iter()
                .find(|f| f.guest_port == 5555)
                .map(|f| f.host_port)
            {
                let sink_opt = sink_for_recover.clone();
                let shut_ref = &shutdown;
                let recover_t0 = restore_t0;
                let _ = std::thread::Builder::new()
                    .name("virgl-surface-recover".to_string())
                    .spawn_scoped(scope, move || {
                        let adb_bin = find_adb_binary();
                        let target = format!("127.0.0.1:{adb_port}");
                        let mut restarted = false;
                        for _ in 0..40 {
                            if shut_ref.load(Ordering::Acquire) {
                                return;
                            }
                            let _ = std::process::Command::new(&adb_bin)
                                .args(["connect", &target])
                                .output();
                            if let Ok(out) = std::process::Command::new(&adb_bin)
                                .args([
                                    "-s",
                                    &target,
                                    "shell",
                                    "setprop",
                                    "ctl.restart",
                                    "surfaceflinger",
                                ])
                                .output()
                            {
                                if out.status.success() {
                                    restarted = true;
                                    break;
                                }
                            }
                            std::thread::sleep(Duration::from_millis(250));
                        }
                        if restarted {
                            if let Some(ref sink) = sink_opt {
                                for _ in 0..150 {
                                    if shut_ref.load(Ordering::Acquire) {
                                        return;
                                    }
                                    if sink.iosurface_frame_count() > 0 {
                                        let ms = recover_t0.elapsed().as_secs_f64() * 1000.0;
                                        eprintln!("[restore] virgl_active={ms:.1}ms");
                                        sink.set_status_banner("graphics restored");
                                        return;
                                    }
                                    std::thread::sleep(Duration::from_millis(100));
                                }
                            }
                        }
                    });
            }
        }
        if let Some(ref sock_path) = control_socket {
            let ctrl_ref = &control;
            let devs_ref = &devs;
            let mem_ref = &mem;
            let cfg_ref = &effective_config;
            let gate_ref = &wake_gate;
            let shut_ref = &shutdown;
            let sink_ref = sink_for_ctrl.as_ref();
            let kbd_ref = kbd_ctrl_handle.as_ref();
            let rot_ref = gpu_ctrl_rotate.as_ref();
            let sock_owned = sock_path.clone();
            let _ = std::thread::Builder::new()
                .name("amulator-control".to_string())
                .spawn_scoped(scope, move || {
                    control_listener_loop(
                        &sock_owned,
                        ctrl_ref,
                        devs_ref,
                        mem_ref,
                        cfg_ref,
                        gate_ref,
                        shut_ref,
                        sink_ref,
                        kbd_ref,
                        rot_ref,
                    );
                });
        }

        for ap_id in 1..num_cpus {
            let vm_ref = &vm;
            let mem_ref = &mem;
            let devs_ref = &devs;
            let gate_ref = &wake_gate;
            let shut_ref = &shutdown;
            let ctrl_ref = &control;
            let ap_snap = snap_vcpus
                .as_ref()
                .and_then(|v| v.get(usize::from(ap_id)).cloned());
            let _ = std::thread::Builder::new()
                .name(format!("vcpu-{ap_id}"))
                .spawn_scoped(scope, move || {
                    set_current_vcpu_id(ap_id);
                    let mut ap_vcpu = if let Some(snap) = ap_snap {
                        let Ok(mut v) = vm_ref.lock().unwrap().create_vcpu() else {
                            return;
                        };
                        if v.restore_state(&snap).is_err() {
                            return;
                        }
                        v
                    } else {
                        let sipi_vec = loop {
                            if shut_ref.load(Ordering::Acquire) {
                                return;
                            }
                            if let Some(vec) = devs_ref.lapic.lock().unwrap().take_sipi(ap_id) {
                                break vec;
                            }
                            gate_ref.wait_vcpu(ap_id);
                        };
                        let Ok(mut v) = vm_ref.lock().unwrap().create_vcpu() else {
                            return;
                        };
                        if v.configure_real_mode().is_err() {
                            return;
                        }
                        let cs = SegmentReg {
                            selector: u16::from(sipi_vec) << 8,
                            base: u64::from(sipi_vec) << 12,
                            limit: 0xffff,
                            access_rights: 0x9b,
                        };
                        let _ = v.set_segment(Segment::Cs, cs);
                        let _ = v.write_reg(Reg::Rip, 0);
                        v
                    };
                    ctrl_ref.active_cpus.fetch_add(1, Ordering::AcqRel);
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
                        Some(ctrl_ref),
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
            Some(&control),
        );
        shutdown.store(true, Ordering::Release);
        control.resume();
        wake_gate.wake();
        res
    })?;

    if print_stats {
        if let Some(ref audio) = devs.audio_host {
            let s = audio.stats();
            eprintln!(
                "[audio] playback_samples={} peak_abs={} underruns={} overruns={} capture_samples={} capture_underruns={} capture_overruns={}",
                s.playback_samples,
                s.playback_peak_abs,
                s.playback_underruns,
                s.playback_overruns,
                s.capture_samples,
                s.capture_underruns,
                s.capture_overruns
            );
        }
    }
    drop(vcpu);
    let mut vm_inner = vm.into_inner().unwrap();
    for (_, gpa, len) in mem.regions() {
        vm_inner.unmap_memory(gpa, len)?;
    }
    Ok(stats)
}

struct VmmControl {
    paused: AtomicBool,
    active_cpus: AtomicUsize,
    parked: (Mutex<usize>, Condvar),
    resume_cv: (Mutex<bool>, Condvar),
    vcpu_snaps: Mutex<Vec<Option<VcpuSnapshot>>>,
}

impl VmmControl {
    fn new(num_cpus: u8) -> Self {
        Self {
            paused: AtomicBool::new(false),
            active_cpus: AtomicUsize::new(1),
            parked: (Mutex::new(0), Condvar::new()),
            resume_cv: (Mutex::new(false), Condvar::new()),
            vcpu_snaps: Mutex::new(vec![None; usize::from(num_cpus.max(1))]),
        }
    }

    fn pause(&self, wake_gate: &VcpuWakeGate, shutdown: &AtomicBool) -> bool {
        let was_paused = self.paused.swap(true, Ordering::AcqRel);
        wake_gate.wake();
        let (lock, cv) = &self.parked;
        let guard = lock.lock().unwrap();
        let _guard = cv
            .wait_while(guard, |count| {
                !shutdown.load(Ordering::Acquire)
                    && *count < self.active_cpus.load(Ordering::Acquire)
            })
            .unwrap();
        !was_paused
    }

    fn resume(&self) {
        for slot in self.vcpu_snaps.lock().unwrap().iter_mut() {
            *slot = None;
        }
        let _g = self.resume_cv.0.lock().unwrap();
        self.paused.store(false, Ordering::Release);
        self.resume_cv.1.notify_all();
    }

    fn park_vcpu<V: Vcpu>(&self, vcpu_id: u8, vcpu: &V, shutdown: &AtomicBool) {
        if let Ok(snap) = vcpu.save_state() {
            let mut snaps = self.vcpu_snaps.lock().unwrap();
            if let Some(slot) = snaps.get_mut(usize::from(vcpu_id)) {
                *slot = Some(snap);
            }
        }
        {
            let (lock, cv) = &self.parked;
            let mut count = lock.lock().unwrap();
            *count += 1;
            cv.notify_all();
        }
        {
            let (lock, cv) = &self.resume_cv;
            let guard = lock.lock().unwrap();
            let _guard = cv
                .wait_while(guard, |_| {
                    self.paused.load(Ordering::Acquire) && !shutdown.load(Ordering::Acquire)
                })
                .unwrap();
        }
        let (lock, cv) = &self.parked;
        let mut count = lock.lock().unwrap();
        *count = count.saturating_sub(1);
        cv.notify_all();
    }
}

struct LoadedSnapshot {
    dir: PathBuf,
    use_zstd: bool,
    sha256_ms: f64,
    clone_ms: f64,
    vcpu_snaps: Vec<VcpuSnapshot>,
    pic_payload: Vec<u8>,
    pit_payload: Vec<u8>,
    cmos_payload: Vec<u8>,
    uart_payload: Vec<u8>,
    pci_payload: Vec<u8>,
    lapic_payload: Vec<u8>,
    ioapic_payload: Option<Vec<u8>>,
    vdev_payload: Vec<u8>,
    ac97_payload: Option<Vec<u8>>,
}

fn load_snapshot_metadata(dir: &Path, config: &mut BootConfig) -> Result<LoadedSnapshot> {
    let bytes = std::fs::read(dir.join("state.amsnap")).map_err(VmmError::Alloc)?;
    let dec = decode_container(&bytes)?;
    let use_zstd = (dec.flags & FLAG_ZSTD_RAM) != 0;

    let vmm_meta = decode_vmm_meta(dec.find(*b"VMM0")?.payload)?;
    let expected_gpu_mode = u8::from(config.gpu_mode == GpuMode::Virgl);
    if vmm_meta.gpu_mode != expected_gpu_mode {
        return Err(SnapshotError::InvalidData(format!(
            "snapshot gpu_mode ({}) does not match current --gpu mode ({expected_gpu_mode})",
            vmm_meta.gpu_mode
        ))
        .into());
    }
    config.cpus = vmm_meta.cpus;
    config.transport = if vmm_meta.transport_pci {
        TransportKind::Pci
    } else {
        TransportKind::Mmio
    };
    config.display_width = vmm_meta.display_width;
    config.display_height = vmm_meta.display_height;
    config.ram_size = dec.ram_size as usize;

    let disk_metas = decode_disk_meta(dec.find(*b"DISK")?.payload)?;
    if config.disks.is_empty() {
        for (idx, dm) in disk_metas.iter().enumerate() {
            let path = if dm.read_only {
                PathBuf::from(&dm.path)
            } else {
                dir.join(format!("live-disk-{idx}.img"))
            };
            config.disks.push(DiskConfig {
                path,
                read_only: dm.read_only,
            });
        }
    }
    if config.disks.len() != disk_metas.len() {
        return Err(SnapshotError::InvalidData(format!(
            "disk count mismatch: snapshot has {}, CLI passed {}",
            disk_metas.len(),
            config.disks.len()
        ))
        .into());
    }
    let mut sha256_ms = 0.0;
    let mut clone_ms = 0.0;
    for (idx, (disk, meta)) in config.disks.iter().zip(disk_metas.iter()).enumerate() {
        if disk.read_only != meta.read_only {
            return Err(
                SnapshotError::InvalidData(format!("disk {idx} read_only mismatch")).into(),
            );
        }
        if meta.read_only {
            let actual_len = std::fs::metadata(&disk.path)
                .map_err(|e| {
                    SnapshotError::InvalidData(format!(
                        "missing base disk {}: {e}",
                        disk.path.display()
                    ))
                })?
                .len();
            if actual_len != meta.byte_len {
                return Err(SnapshotError::InvalidData(format!(
                    "base disk {} size mismatch (expected {}, got {actual_len})",
                    disk.path.display(),
                    meta.byte_len
                ))
                .into());
            }
            if let Some(expected_hash) = meta.sha256 {
                let ht0 = std::time::Instant::now();
                let actual_hash = sha256_file_cached(&disk.path, config.verify_images)?;
                sha256_ms += ht0.elapsed().as_secs_f64() * 1000.0;
                if actual_hash != expected_hash {
                    return Err(SnapshotError::InvalidData(format!(
                        "base disk {} SHA-256 mismatch (snapshot does not match current image)",
                        disk.path.display()
                    ))
                    .into());
                }
            }
        } else {
            let ct0 = std::time::Instant::now();
            let src_clone = dir.join(format!("disk-{idx}.img"));
            clone_or_copy_disk(&src_clone, &disk.path)?;
            clone_ms += ct0.elapsed().as_secs_f64() * 1000.0;
        }
    }

    if config.net_forwards.is_empty() {
        config.net_forwards = decode_net_meta(dec.find(*b"NET0")?.payload)?;
    }

    let vcpu_snaps = decode_vcpus(dec.find(*b"VCPU")?.payload, usize::from(vmm_meta.cpus))?;
    Ok(LoadedSnapshot {
        dir: dir.to_path_buf(),
        use_zstd,
        sha256_ms,
        clone_ms,
        vcpu_snaps,
        pic_payload: dec.find(*b"PIC0")?.payload.to_vec(),
        pit_payload: dec.find(*b"PIT0")?.payload.to_vec(),
        cmos_payload: dec.find(*b"CMOS")?.payload.to_vec(),
        uart_payload: dec.find(*b"UART")?.payload.to_vec(),
        pci_payload: dec.find(*b"PCI0")?.payload.to_vec(),
        lapic_payload: dec.find(*b"LAPI")?.payload.to_vec(),
        ioapic_payload: dec.find(*b"IOAP").ok().map(|s| s.payload.to_vec()),
        vdev_payload: dec.find(*b"VDEV")?.payload.to_vec(),
        ac97_payload: dec.find(*b"AC97").ok().map(|s| s.payload.to_vec()),
    })
}

fn apply_loaded_snapshot(devs: &PlatformDevices, snap: &LoadedSnapshot) -> Result<()> {
    devs.pic
        .lock()
        .unwrap()
        .restore_state(&mut SnapshotReader::new(&snap.pic_payload), 1)?;
    devs.pit
        .lock()
        .unwrap()
        .restore_state(&mut SnapshotReader::new(&snap.pit_payload), 1)?;
    devs.cmos
        .lock()
        .unwrap()
        .restore_state(&mut SnapshotReader::new(&snap.cmos_payload), 1)?;
    devs.uart
        .lock()
        .unwrap()
        .restore_state(&mut SnapshotReader::new(&snap.uart_payload), 1)?;
    devs.pci
        .lock()
        .unwrap()
        .restore_state(&mut SnapshotReader::new(&snap.pci_payload), 1)?;
    devs.lapic
        .lock()
        .unwrap()
        .restore_state(&mut SnapshotReader::new(&snap.lapic_payload), 1)?;
    if let Some(ref ioapic_payload) = snap.ioapic_payload {
        devs.ioapic
            .lock()
            .unwrap()
            .restore_state(&mut SnapshotReader::new(ioapic_payload), 1)?;
    }

    let mut vr = SnapshotReader::new(&snap.vdev_payload);
    let count = vr.read_u32()? as usize;
    if count != devs.virtio_devs.len() {
        return Err(SnapshotError::InvalidBounds("virtio device count mismatch").into());
    }
    for (_, dev) in &devs.virtio_devs {
        let bytes = vr.read_bytes(128 * 1024 * 1024)?;
        let mut dev_guard = dev.lock().unwrap();
        let mut dr = SnapshotReader::new(&bytes);
        dev_guard.restore_transport_state(&mut dr, 1)?;
        dr.finish()?;
        dev_guard.on_post_restore();
    }
    vr.finish()?;
    if let (Some(ref ac97), Some(ref payload)) = (&devs.ac97, &snap.ac97_payload) {
        let mut ar = SnapshotReader::new(payload);
        ac97.lock().unwrap().restore_state(&mut ar, 1)?;
        ar.finish()?;
    }
    Ok(())
}

fn find_adb_binary() -> String {
    if let Ok(home) = std::env::var("HOME") {
        let sdk_adb = format!("{home}/Library/Android/sdk/platform-tools/adb");
        if std::path::Path::new(&sdk_adb).exists() {
            return sdk_adb;
        }
    }
    "adb".to_string()
}

fn save_vm_snapshot(
    dir: &Path,
    use_zstd: bool,
    control: &VmmControl,
    devs: &PlatformDevices,
    mem: &GuestMemory,
    config: &BootConfig,
) -> std::result::Result<(), String> {
    for (_, dev) in &devs.virtio_devs {
        dev.lock()
            .unwrap()
            .prepare_snapshot()
            .map_err(|e| e.to_string())?;
    }
    std::fs::create_dir_all(dir).map_err(|e| format!("create snapshot dir: {e}"))?;

    save_sparse_ram(mem, dir, use_zstd).map_err(|e| e.to_string())?;

    let mut disk_metas = Vec::with_capacity(config.disks.len());
    for (idx, disk) in config.disks.iter().enumerate() {
        let byte_len = std::fs::metadata(&disk.path)
            .map_err(|e| format!("stat {}: {e}", disk.path.display()))?
            .len();
        let sha256 = if disk.read_only {
            Some(sha256_file_cached(&disk.path, config.verify_images).map_err(|e| e.to_string())?)
        } else {
            clone_or_copy_disk(&disk.path, &dir.join(format!("disk-{idx}.img")))
                .map_err(|e| e.to_string())?;
            None
        };
        disk_metas.push(DiskSnapMeta {
            read_only: disk.read_only,
            byte_len,
            sha256,
            path: disk.path.to_string_lossy().into_owned(),
        });
    }

    let snaps_guard = control.vcpu_snaps.lock().unwrap();
    let vcpu_snaps: Vec<VcpuSnapshot> = snaps_guard.iter().filter_map(|s| s.clone()).collect();
    if vcpu_snaps.len() != usize::from(config.cpus.max(1)) {
        return Err(format!(
            "only {}/{} vCPUs captured (APs may not be started yet)",
            vcpu_snaps.len(),
            config.cpus
        ));
    }

    let mut pic_w = SnapshotWriter::new();
    devs.pic
        .lock()
        .unwrap()
        .save_state(&mut pic_w)
        .map_err(|e| e.to_string())?;
    let mut pit_w = SnapshotWriter::new();
    devs.pit
        .lock()
        .unwrap()
        .save_state(&mut pit_w)
        .map_err(|e| e.to_string())?;
    let mut cmos_w = SnapshotWriter::new();
    devs.cmos
        .lock()
        .unwrap()
        .save_state(&mut cmos_w)
        .map_err(|e| e.to_string())?;
    let mut uart_w = SnapshotWriter::new();
    devs.uart
        .lock()
        .unwrap()
        .save_state(&mut uart_w)
        .map_err(|e| e.to_string())?;
    let mut pci_w = SnapshotWriter::new();
    devs.pci
        .lock()
        .unwrap()
        .save_state(&mut pci_w)
        .map_err(|e| e.to_string())?;
    let mut lapic_w = SnapshotWriter::new();
    devs.lapic
        .lock()
        .unwrap()
        .save_state(&mut lapic_w)
        .map_err(|e| e.to_string())?;
    let mut ioapic_w = SnapshotWriter::new();
    devs.ioapic
        .lock()
        .unwrap()
        .save_state(&mut ioapic_w)
        .map_err(|e| e.to_string())?;

    let mut vdev_w = SnapshotWriter::new();
    vdev_w.write_u32(devs.virtio_devs.len() as u32);
    for (_, dev) in &devs.virtio_devs {
        let mut dw = SnapshotWriter::new();
        dev.lock()
            .unwrap()
            .save_transport_state(&mut dw)
            .map_err(|e| e.to_string())?;
        vdev_w
            .write_bytes(dw.as_slice())
            .map_err(|e| e.to_string())?;
    }

    let vmm_payload = encode_vmm_meta(&VmmSnapMeta {
        cpus: config.cpus.max(1),
        transport_pci: config.transport == TransportKind::Pci,
        display_width: config.display_width,
        display_height: config.display_height,
        has_display: true,
        gpu_mode: u8::from(config.gpu_mode == GpuMode::Virgl),
    });
    let mut sections = vec![
        OwnedSection {
            tag: *b"VMM0",
            version: 1,
            payload: vmm_payload,
        },
        OwnedSection {
            tag: *b"VCPU",
            version: 1,
            payload: encode_vcpus(&vcpu_snaps).map_err(|e| e.to_string())?,
        },
        OwnedSection {
            tag: *b"LAPI",
            version: 1,
            payload: lapic_w.into_vec(),
        },
        OwnedSection {
            tag: *b"IOAP",
            version: 1,
            payload: ioapic_w.into_vec(),
        },
        OwnedSection {
            tag: *b"PIC0",
            version: 1,
            payload: pic_w.into_vec(),
        },
        OwnedSection {
            tag: *b"PIT0",
            version: 1,
            payload: pit_w.into_vec(),
        },
        OwnedSection {
            tag: *b"CMOS",
            version: 1,
            payload: cmos_w.into_vec(),
        },
        OwnedSection {
            tag: *b"UART",
            version: 1,
            payload: uart_w.into_vec(),
        },
        OwnedSection {
            tag: *b"PCI0",
            version: 1,
            payload: pci_w.into_vec(),
        },
        OwnedSection {
            tag: *b"VDEV",
            version: 1,
            payload: vdev_w.into_vec(),
        },
        OwnedSection {
            tag: *b"DISK",
            version: 1,
            payload: encode_disk_meta(&disk_metas).map_err(|e| e.to_string())?,
        },
        OwnedSection {
            tag: *b"NET0",
            version: 1,
            payload: encode_net_meta(&config.net_forwards),
        },
    ];
    if let Some(ref ac97) = devs.ac97 {
        let mut ac97_w = SnapshotWriter::new();
        ac97.lock()
            .unwrap()
            .save_state(&mut ac97_w)
            .map_err(|e| e.to_string())?;
        sections.push(OwnedSection {
            tag: *b"AC97",
            version: 1,
            payload: ac97_w.into_vec(),
        });
    }
    let flags = if use_zstd { FLAG_ZSTD_RAM } else { 0 };
    let container =
        encode_container(flags, mem.size() as u64, &sections).map_err(|e| e.to_string())?;
    let tmp = dir.join("state.amsnap.tmp");
    std::fs::write(&tmp, &container).map_err(|e| format!("write state.amsnap: {e}"))?;
    std::fs::rename(&tmp, dir.join("state.amsnap"))
        .map_err(|e| format!("rename state.amsnap: {e}"))?;
    Ok(())
}

#[cfg(not(unix))]
#[allow(clippy::too_many_arguments)]
fn control_listener_loop(
    _sock_path: &Path,
    _control: &VmmControl,
    _devs: &PlatformDevices,
    _mem: &GuestMemory,
    _config: &BootConfig,
    _wake_gate: &VcpuWakeGate,
    _shutdown: &AtomicBool,
    _display_sink: Option<&Arc<dyn DisplaySink>>,
    _kbd_handle: Option<&amulator_virtio::InputEventHandle>,
    _gpu_rotate: Option<&amulator_virtio::gpu::GpuRotateHandle>,
) {
}

#[cfg(unix)]
#[allow(clippy::too_many_arguments)]
fn control_listener_loop(
    sock_path: &Path,
    control: &VmmControl,
    devs: &PlatformDevices,
    mem: &GuestMemory,
    config: &BootConfig,
    wake_gate: &VcpuWakeGate,
    shutdown: &AtomicBool,
    display_sink: Option<&Arc<dyn DisplaySink>>,
    kbd_handle: Option<&amulator_virtio::InputEventHandle>,
    gpu_rotate: Option<&amulator_virtio::gpu::GpuRotateHandle>,
) {
    let _ = std::fs::remove_file(sock_path);
    let listener = match UnixListener::bind(sock_path) {
        Ok(l) => l,
        Err(e) => {
            warn!(path = %sock_path.display(), "control socket bind failed: {e}");
            return;
        }
    };
    let _ = listener.set_nonblocking(true);

    while !shutdown.load(Ordering::Acquire) {
        match listener.accept() {
            Ok((stream, _)) => {
                handle_control_client(
                    stream,
                    control,
                    devs,
                    mem,
                    config,
                    wake_gate,
                    shutdown,
                    display_sink,
                    kbd_handle,
                    gpu_rotate,
                );
            }
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                std::thread::sleep(Duration::from_millis(25));
            }
            Err(_) => break,
        }
    }
    let _ = std::fs::remove_file(sock_path);
}

#[cfg(unix)]
#[allow(clippy::too_many_arguments)]
fn handle_control_client(
    mut stream: UnixStream,
    control: &VmmControl,
    devs: &PlatformDevices,
    mem: &GuestMemory,
    config: &BootConfig,
    wake_gate: &VcpuWakeGate,
    shutdown: &AtomicBool,
    display_sink: Option<&Arc<dyn DisplaySink>>,
    kbd_handle: Option<&amulator_virtio::InputEventHandle>,
    gpu_rotate: Option<&amulator_virtio::gpu::GpuRotateHandle>,
) {
    use crate::control::{
        format_reply, parse_control_line, read_bounded_line, ControlCommand, KeyAction,
    };

    let _ = stream.set_nonblocking(false);
    let mut reader = BufReader::new(match stream.try_clone() {
        Ok(s) => s,
        Err(_) => return,
    });
    loop {
        let line = match read_bounded_line(&mut reader) {
            Ok(Some(l)) => l,
            Ok(None) => break,
            Err(e) => {
                let _ = stream.write_all(format!("ERR {e}\n").as_bytes());
                break;
            }
        };
        let parsed = match parse_control_line(&line) {
            Ok(p) => p,
            Err(e) => {
                let _ = stream.write_all(format!("ERR {e}\n").as_bytes());
                continue;
            }
        };
        let v = parsed.versioned;
        let reply = match parsed.cmd {
            ControlCommand::Status => {
                let st = if control.paused.load(Ordering::Acquire) {
                    "paused"
                } else {
                    "running"
                };
                format_reply(v, true, st)
            }
            ControlCommand::Stats => {
                let frames = display_sink.map(|s| s.frame_count()).unwrap_or(0);
                let io = display_sink.map(|s| s.iosurface_frame_count()).unwrap_or(0);
                let xr = display_sink.map(|s| s.xrgb_frame_count()).unwrap_or(0);
                let cpus = control.active_cpus.load(Ordering::Acquire);
                format_reply(
                    v,
                    true,
                    &format!("cpus={cpus} frames={frames} iosurface={io} xrgb={xr}"),
                )
            }
            ControlCommand::Pause => {
                control.pause(wake_gate, shutdown);
                format_reply(v, true, "paused")
            }
            ControlCommand::Resume => {
                control.resume();
                format_reply(v, true, "running")
            }
            ControlCommand::Quit => {
                shutdown.store(true, Ordering::Release);
                control.resume();
                wake_gate.wake();
                let _ = stream.write_all(format_reply(v, true, "quitting").as_bytes());
                break;
            }
            ControlCommand::Key { code, action } => {
                if let Some(kbd) = kbd_handle {
                    match action {
                        KeyAction::Press => {
                            kbd.push(DisplayInputEvent::Key {
                                keycode: code,
                                pressed: true,
                            });
                        }
                        KeyAction::Release => {
                            kbd.push(DisplayInputEvent::Key {
                                keycode: code,
                                pressed: false,
                            });
                        }
                        KeyAction::Tap => {
                            kbd.push(DisplayInputEvent::Key {
                                keycode: code,
                                pressed: true,
                            });
                            kbd.push(DisplayInputEvent::Key {
                                keycode: code,
                                pressed: false,
                            });
                        }
                    }
                    format_reply(v, true, &format!("key {code}"))
                } else {
                    format_reply(v, false, "keyboard device not attached")
                }
            }
            ControlCommand::Rotate { clockwise: _ } => {
                if let Some(rot) = gpu_rotate {
                    rot.trigger();
                    format_reply(v, true, "rotated")
                } else {
                    format_reply(v, false, "display device not attached")
                }
            }
            ControlCommand::Screenshot { path } => {
                if let Some((w, h, rgba)) = display_sink.and_then(|s| s.snapshot_rgba()) {
                    match amulator_display::write_png_rgba(Path::new(&path), w, h, &rgba) {
                        Ok(()) => format_reply(v, true, &format!("screenshot {path} ({w}x{h})")),
                        Err(e) => format_reply(v, false, &e.to_string()),
                    }
                } else {
                    format_reply(v, false, "no scanout frame available")
                }
            }
            ControlCommand::SnapshotSave { zstd, dir } => {
                let initiated_pause = control.pause(wake_gate, shutdown);
                let res = save_vm_snapshot(Path::new(&dir), zstd, control, devs, mem, config);
                if initiated_pause {
                    control.resume();
                }
                match res {
                    Ok(()) => format_reply(v, true, &format!("saved {dir}")),
                    Err(e) => format_reply(v, false, &e.to_string()),
                }
            }
            ControlCommand::SnapshotRestore { dir } => format_reply(
                v,
                false,
                &format!("live restore not supported; restart with --restore {dir}"),
            ),
            ControlCommand::SnapshotList { dir } => {
                let p = Path::new(&dir);
                if !p.exists() {
                    format_reply(v, true, "")
                } else {
                    let mut names = Vec::new();
                    if let Ok(rd) = std::fs::read_dir(p) {
                        for entry in rd.flatten() {
                            let ep = entry.path();
                            if ep.is_dir() && ep.join("state.amsnap").exists() {
                                if let Some(n) = ep.file_name().and_then(|s| s.to_str()) {
                                    names.push(n.to_string());
                                }
                            }
                        }
                    }
                    names.sort();
                    format_reply(v, true, &names.join(","))
                }
            }
            ControlCommand::SetClipboard { text } => {
                if let Ok(mut child) = std::process::Command::new("pbcopy")
                    .stdin(std::process::Stdio::piped())
                    .spawn()
                {
                    if let Some(mut stdin) = child.stdin.take() {
                        let _ = stdin.write_all(text.as_bytes());
                    }
                    let _ = child.wait();
                    format_reply(v, true, "clipboard updated")
                } else {
                    format_reply(v, false, "pbcopy unavailable")
                }
            }
            ControlCommand::Battery { level, ac } => {
                let status = if ac {
                    if level >= 100 {
                        5
                    } else {
                        2
                    }
                } else {
                    3
                };
                let cmd_str = format!(
                    "cmd battery set present 1 && cmd battery set level {level} && cmd battery set ac {} && cmd battery set status {status}",
                    u8::from(ac)
                );
                match run_adb_shell(config, &cmd_str) {
                    Ok(()) => format_reply(v, true, &format!("battery {level}% ac={ac}")),
                    Err(e) => format_reply(v, false, &e),
                }
            }
            ControlCommand::Location { lat, lon } => {
                let cmd_str = format!(
                    "appops set com.android.shell android:mock_location allow && (cmd location providers add-test-provider gps 2>/dev/null || true) && cmd location providers set-test-provider-enabled gps true && cmd location providers set-test-provider-location gps --location {lat:.6},{lon:.6}"
                );
                match run_adb_shell(config, &cmd_str) {
                    Ok(()) => format_reply(v, true, &format!("location {lat:.6},{lon:.6}")),
                    Err(e) => format_reply(v, false, &e),
                }
            }
        };
        let _ = stream.write_all(reply.as_bytes());
    }
}

fn run_adb_shell(config: &BootConfig, cmd_str: &str) -> std::result::Result<(), String> {
    let adb_port = config
        .net_forwards
        .iter()
        .find(|f| f.guest_port == 5555)
        .map(|f| f.host_port)
        .unwrap_or(5555);
    let target = format!("127.0.0.1:{adb_port}");
    let adb = ["adb", "/opt/homebrew/bin/adb", "/usr/local/bin/adb"]
        .into_iter()
        .find(|p| {
            std::process::Command::new(p)
                .arg("version")
                .output()
                .is_ok()
        })
        .map(PathBuf::from)
        .or_else(|| {
            std::env::var_os("HOME")
                .map(|h| PathBuf::from(h).join("Library/Android/sdk/platform-tools/adb"))
        })
        .filter(|p| p.exists() || p.as_os_str() == "adb")
        .ok_or_else(|| "adb not found".to_string())?;
    let _ = std::process::Command::new(&adb)
        .args(["connect", &target])
        .output();
    let out = std::process::Command::new(&adb)
        .args(["-s", &target, "shell", cmd_str])
        .output()
        .map_err(|e| e.to_string())?;
    if out.status.success() {
        Ok(())
    } else {
        Err(format!(
            "adb failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ))
    }
}

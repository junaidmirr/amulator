use std::io::Write;
use std::sync::{Arc, Mutex};
use std::time::Instant;

use amulator_hv::{HvError, HvfHypervisor, Hypervisor, MemPerm, Reg, Vcpu, Vm, VmExit};
use amulator_vmm::{boot_linux, GuestMemory, VmmError};

struct FirstByteTracker {
    start: Instant,
    first_byte_ns: Arc<Mutex<Option<u128>>>,
}

impl Write for FirstByteTracker {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let mut guard = self.first_byte_ns.lock().unwrap();
        if guard.is_none() && !buf.is_empty() {
            *guard = Some(self.start.elapsed().as_nanos());
        }
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn synthetic_bzimage() -> Vec<u8> {
    let payload_off = 5 * 512;
    let mut img = vec![0u8; payload_off + 0x300];
    img[0x1f1] = 4;
    img[0x1fe..0x200].copy_from_slice(&0xaa55u16.to_le_bytes());
    img[0x202..0x206].copy_from_slice(&0x5372_6448u32.to_le_bytes());
    img[0x206..0x208].copy_from_slice(&0x020fu16.to_le_bytes());
    img[0x214..0x218].copy_from_slice(&0x10_0000u32.to_le_bytes());
    let entry_off = payload_off + 0x200;
    let code = [0x66, 0xba, 0xf8, 0x03, 0xb0, b'X', 0xee, 0xfa, 0xf4];
    img[entry_off..entry_off + code.len()].copy_from_slice(&code);
    img
}

fn main() {
    let hv = HvfHypervisor::new();
    if !hv.is_supported() {
        eprintln!("Hypervisor.framework not supported (kern.hv_support != 1)");
        return;
    }

    // 1. VM create/destroy
    let vm_iters = 50;
    let start = Instant::now();
    for _ in 0..vm_iters {
        match hv.create_vm() {
            Ok(vm) => drop(vm),
            Err(HvError::Denied) => {
                eprintln!("HV_DENIED: run ./scripts/codesign.sh on the bench binary first");
                return;
            }
            Err(e) => panic!("create_vm failed: {e}"),
        }
    }
    println!(
        "VM create/destroy: {:.2} us/iter ({vm_iters} iters)",
        start.elapsed().as_secs_f64() * 1e6 / f64::from(vm_iters)
    );

    // 2. VM exit round-trip
    let mut vm = hv.create_vm().expect("create_vm");
    let mut mem = GuestMemory::new(64 * 1024).expect("GuestMemory::new");
    mem.write_bytes(0x1000, &[0xee, 0xeb, 0xfd])
        .expect("write_bytes");

    let mut vcpu = vm.create_vcpu().expect("create_vcpu");
    // SAFETY: `mem` outlives `vcpu` and is explicitly unmapped before drop.
    unsafe {
        vm.map_memory(mem.host_ptr(), mem.base_addr(), mem.size(), MemPerm::RWX)
            .expect("map_memory");
    }
    vcpu.configure_real_mode().expect("configure_real_mode");
    vcpu.write_reg(Reg::Rip, 0x1000).expect("write RIP");
    vcpu.write_reg(Reg::Rdx, 0x3f8).expect("write RDX");

    if let VmExit::IoOut { insn_len, .. } = vcpu.run().expect("warmup") {
        vcpu.advance_rip(insn_len).expect("advance_rip");
    }

    let exit_iters = 10_000u64;
    let start = Instant::now();
    for _ in 0..exit_iters {
        match vcpu.run().expect("vcpu.run") {
            VmExit::IoOut { insn_len, .. } => {
                vcpu.advance_rip(insn_len).expect("advance_rip");
            }
            other => panic!("unexpected exit: {other:?}"),
        }
    }
    println!(
        "VM exit round-trip: {:.2} us/exit ({exit_iters} exits)",
        start.elapsed().as_secs_f64() * 1e6 / (exit_iters as f64)
    );

    drop(vcpu);
    vm.unmap_memory(mem.base_addr(), mem.size())
        .expect("unmap_memory");
    drop(vm);

    // 3. Boot-to-first-serial-output
    let kernel = synthetic_bzimage();
    let first_byte_ns = Arc::new(Mutex::new(None));
    let tracker = FirstByteTracker {
        start: Instant::now(),
        first_byte_ns: first_byte_ns.clone(),
    };
    match boot_linux(&hv, &kernel, None, "console=ttyS0", Box::new(tracker), None) {
        Ok(_) => {
            if let Some(ns) = *first_byte_ns.lock().unwrap() {
                println!("Boot to first serial byte: {:.2} ms", (ns as f64) / 1e6);
            }
        }
        Err(VmmError::Hv(HvError::Denied)) => eprintln!("HV_DENIED on boot bench"),
        Err(e) => panic!("boot bench failed: {e}"),
    }
}

use std::time::Instant;

use amulator_hv::{HvError, HvfHypervisor, Hypervisor, MemPerm, Reg, Vcpu, Vm, VmExit};
use amulator_vmm::GuestMemory;

fn main() {
    let hv = HvfHypervisor::new();
    if !hv.is_supported() {
        eprintln!("Hypervisor.framework not supported (kern.hv_support != 1)");
        return;
    }

    // 1. Benchmark VM create + destroy time.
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
    let vm_elapsed = start.elapsed();
    println!(
        "VM create/destroy: {:.2} us/iter ({vm_iters} iters)",
        vm_elapsed.as_secs_f64() * 1e6 / f64::from(vm_iters)
    );

    // 2. Benchmark VM exit round-trip time using `out dx, al` in a tight loop:
    //    0x1000: out dx, al (0xEE)
    //    0x1001: jmp -3     (0xEB 0xFD)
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

    // Warmup one exit (faults in EPT page).
    if let VmExit::IoOut { insn_len, .. } = vcpu.run().expect("warmup run") {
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
    let exit_elapsed = start.elapsed();
    println!(
        "VM exit round-trip: {:.2} us/exit ({exit_iters} exits)",
        exit_elapsed.as_secs_f64() * 1e6 / (exit_iters as f64)
    );

    drop(vcpu);
    vm.unmap_memory(mem.base_addr(), mem.size())
        .expect("unmap_memory");
}

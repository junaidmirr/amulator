use amulator_hv::{HvError, HvfHypervisor, Hypervisor};
use amulator_vmm::{run_hello_guest, GuestMode, StopReason, VmmError};

#[test]
fn hvf_runs_hello_guest_and_halts() {
    let hv = HvfHypervisor::new();
    if !hv.is_supported() {
        eprintln!("SKIP: Hypervisor.framework not supported on this host (kern.hv_support != 1)");
        return;
    }

    let mut serial_out = Vec::new();
    match run_hello_guest(&hv, GuestMode::RealMode, &mut serial_out) {
        Ok(stats) => {
            assert_eq!(stats.stop_reason, StopReason::Halted);
            assert_eq!(stats.exits, 18);
            assert_eq!(String::from_utf8_lossy(&serial_out), "hello from guest\n");
        }
        Err(VmmError::Hv(HvError::Denied)) => {
            eprintln!(
                "SKIP: HVF returned HV_DENIED (test binary not signed with com.apple.security.hypervisor)"
            );
        }
        Err(e) => panic!("unexpected VMM error: {e}"),
    }
}

use std::io::Write;
use std::sync::{Arc, Mutex};

use amulator_hv::{HvError, HvfHypervisor, Hypervisor};
use amulator_vmm::{boot_linux, run_hello_guest, GuestMode, StopReason, VmmError};

// HVF allows only one active VM per process, so integration tests must serialize.
static VM_LOCK: Mutex<()> = Mutex::new(());

struct SharedBuf(Arc<Mutex<Vec<u8>>>);
impl Write for SharedBuf {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[test]
fn hvf_runs_hello_guest_real_and_long_mode() {
    let _guard = VM_LOCK.lock().unwrap();
    let hv = HvfHypervisor::new();
    if !hv.is_supported() {
        eprintln!("SKIP: Hypervisor.framework not supported on this host (kern.hv_support != 1)");
        return;
    }

    for mode in [GuestMode::RealMode, GuestMode::LongMode] {
        let mut serial_out = Vec::new();
        match run_hello_guest(&hv, mode, &mut serial_out) {
            Ok(stats) => {
                assert_eq!(stats.stop_reason, StopReason::Halted);
                assert_eq!(String::from_utf8_lossy(&serial_out), "hello from guest\n");
            }
            Err(VmmError::Hv(HvError::Denied)) => {
                eprintln!(
                    "SKIP: HVF returned HV_DENIED (test binary not signed with com.apple.security.hypervisor)"
                );
                return;
            }
            Err(e) => panic!("unexpected VMM error in {mode:?}: {e}"),
        }
    }
}

/// Builds a minimal valid x86_64 bzImage whose `startup_64` prints `"amulator-boot-ok\n"`
/// to COM1 (`0x3f8`) and powers off with `cli; hlt`.
fn build_synthetic_bzimage() -> Vec<u8> {
    let setup_sects = 4usize;
    let payload_off = (setup_sects + 1) * 512;
    let mut img = vec![0u8; payload_off + 0x300];
    img[0x1f1] = setup_sects as u8;
    img[0x1fe..0x200].copy_from_slice(&0xaa55u16.to_le_bytes());
    img[0x202..0x206].copy_from_slice(&0x5372_6448u32.to_le_bytes()); // HdrS
    img[0x206..0x208].copy_from_slice(&0x020fu16.to_le_bytes()); // version 2.15
    img[0x214..0x218].copy_from_slice(&0x10_0000u32.to_le_bytes()); // code32_start

    // startup_64 is at code32_start + 0x200
    let entry_off = payload_off + 0x200;
    let mut code: Vec<u8> = vec![0x66, 0xba, 0xf8, 0x03]; // mov dx, 0x3f8
    for &b in b"amulator-boot-ok\n" {
        code.extend_from_slice(&[0xb0, b, 0xee]); // mov al, b; out dx, al
    }
    code.extend_from_slice(&[0xfa, 0xf4]); // cli; hlt
    img[entry_off..entry_off + code.len()].copy_from_slice(&code);
    img
}

#[test]
fn hvf_boots_bzimage_and_prints_ok() {
    let _guard = VM_LOCK.lock().unwrap();
    let hv = HvfHypervisor::new();
    if !hv.is_supported() {
        eprintln!("SKIP: Hypervisor.framework not supported");
        return;
    }

    let (kernel, initrd) = match std::env::var("AMULATOR_TEST_KERNEL") {
        Ok(path) => {
            let k = std::fs::read(&path).expect("read AMULATOR_TEST_KERNEL");
            let rd = std::env::var("AMULATOR_TEST_INITRD")
                .ok()
                .map(|p| std::fs::read(p).expect("read AMULATOR_TEST_INITRD"));
            (k, rd)
        }
        Err(_) => (build_synthetic_bzimage(), None),
    };

    let out = Arc::new(Mutex::new(Vec::new()));
    match boot_linux(
        &hv,
        &kernel,
        initrd.as_deref(),
        "console=ttyS0 earlyprintk=serial,ttyS0",
        Box::new(SharedBuf(out.clone())),
        None,
    ) {
        Ok(stats) => {
            let text = String::from_utf8_lossy(&out.lock().unwrap()).into_owned();
            assert_eq!(
                stats.stop_reason,
                StopReason::Halted,
                "serial output so far: {text:?}"
            );
            assert!(
                text.contains("amulator-boot-ok"),
                "expected amulator-boot-ok in serial output, got: {text:?}"
            );
        }
        Err(VmmError::Hv(HvError::Denied)) => {
            eprintln!("SKIP: HVF returned HV_DENIED (unsigned test binary)");
        }
        Err(e) => panic!("unexpected boot error: {e}"),
    }
}

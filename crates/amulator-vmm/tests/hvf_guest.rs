use std::io::Write;
use std::sync::{Arc, Mutex};

use amulator_hv::{HvError, HvfHypervisor, Hypervisor};
use amulator_vmm::{
    boot_linux, boot_linux_with_config, run_hello_guest, BootConfig, DiskConfig, GuestMode,
    StopReason, VmmError,
};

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

/// Builds a minimal valid x86_64 bzImage whose 32-bit entry (`0x10_0000`) sets up 4-level
/// identity page tables, switches 32 -> 64-bit mode itself, does an I/O exit, jumps > 64 KiB
/// to `0x12_0000`, prints `"amulator-boot-ok\n"`, and halts.
fn build_synthetic_bzimage() -> Vec<u8> {
    let setup_sects = 4usize;
    let payload_off = (setup_sects + 1) * 512;
    let mut img = vec![0u8; payload_off + 0x2_0100];
    img[0x1f1] = setup_sects as u8;
    img[0x1fe..0x200].copy_from_slice(&0xaa55u16.to_le_bytes());
    img[0x202..0x206].copy_from_slice(&0x5372_6448u32.to_le_bytes()); // HdrS
    img[0x206..0x208].copy_from_slice(&0x020fu16.to_le_bytes()); // version 2.15
    img[0x214..0x218].copy_from_slice(&0x10_0000u32.to_le_bytes()); // code32_start

    // 32-bit entry at 0x10_0000:
    //   1. Write 4-level page tables at 0x2000/0x3000/0x4000 (2 MiB identity page)
    //   2. Enable CR4.PAE, CR3=0x2000, EFER.LME, CR0.PG
    //   3. Far jump 0x08:0x10_0080 (64-bit)
    let code32: Vec<u8> = vec![
        // mov dword [0x2000], 0x3003; mov dword [0x2004], 0
        0xc7, 0x05, 0x00, 0x20, 0x00, 0x00, 0x03, 0x30, 0x00, 0x00, 0xc7, 0x05, 0x04, 0x20, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00,
        // mov dword [0x3000], 0x4003; mov dword [0x3004], 0
        0xc7, 0x05, 0x00, 0x30, 0x00, 0x00, 0x03, 0x40, 0x00, 0x00, 0xc7, 0x05, 0x04, 0x30, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, // mov dword [0x4000], 0x83; mov dword [0x4004], 0
        0xc7, 0x05, 0x00, 0x40, 0x00, 0x00, 0x83, 0x00, 0x00, 0x00, 0xc7, 0x05, 0x04, 0x40, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, // mov eax, 0x2000; mov cr3, eax
        0xb8, 0x00, 0x20, 0x00, 0x00, 0x0f, 0x22, 0xd8,
        // mov eax, cr4; or eax, 0x20; mov cr4, eax
        0x0f, 0x20, 0xe0, 0x83, 0xc8, 0x20, 0x0f, 0x22, 0xe0,
        // mov ecx, 0xc0000080; rdmsr; or eax, 0x100; wrmsr
        0xb9, 0x80, 0x00, 0x00, 0xc0, 0x0f, 0x32, 0x0d, 0x00, 0x01, 0x00, 0x00, 0x0f, 0x30,
        // mov eax, cr0; or eax, 0x80000000; mov cr0, eax
        0x0f, 0x20, 0xc0, 0x0d, 0x00, 0x00, 0x00, 0x80, 0x0f, 0x22, 0xc0,
        // jmp 0x08:0x10_0080
        0xea, 0x80, 0x00, 0x10, 0x00, 0x08, 0x00,
    ];
    img[payload_off..payload_off + code32.len()].copy_from_slice(&code32);

    // 64-bit code at 0x10_0080:
    //   1. I/O exit ('a')
    //   2. Far/64-bit jump > 64 KiB to 0x12_0000
    let mut code64_lo: Vec<u8> = vec![
        0x66, 0xba, 0xf8, 0x03, // mov dx, 0x3f8
        0xb0, b'a', 0xee, // mov al, 'a'; out dx, al
        0x48, 0xb8, // mov rax, 0x12_0000
    ];
    code64_lo.extend_from_slice(&0x12_0000u64.to_le_bytes());
    code64_lo.extend_from_slice(&[0xff, 0xe0]); // jmp rax
    img[payload_off + 0x80..payload_off + 0x80 + code64_lo.len()].copy_from_slice(&code64_lo);

    // 64-bit code at 0x12_0000 (> 64 KiB away): print "mulator-boot-ok\n" and halt.
    let mut code64_hi: Vec<u8> = Vec::new();
    for &b in b"mulator-boot-ok\n" {
        code64_hi.extend_from_slice(&[0xb0, b, 0xee]);
    }
    code64_hi.extend_from_slice(&[0xfa, 0xf4]); // cli; hlt
    img[payload_off + 0x2_0000..payload_off + 0x2_0000 + code64_hi.len()]
        .copy_from_slice(&code64_hi);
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

#[test]
fn hvf_boots_alpine_linux_to_init() {
    let _guard = VM_LOCK.lock().unwrap();
    let hv = HvfHypervisor::new();
    if !hv.is_supported() {
        eprintln!("SKIP: Hypervisor.framework not supported");
        return;
    }

    let manifest_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    let alpine_dir = manifest_dir.join("../../target/alpine");
    let kernel_path = alpine_dir.join("vmlinuz-virt");
    let initrd_path = alpine_dir.join("initramfs-virt");
    if !kernel_path.exists() || !initrd_path.exists() {
        eprintln!("SKIP: Alpine test kernel not found (run ./scripts/fetch-test-kernel.sh)");
        return;
    }

    let kernel = std::fs::read(&kernel_path).expect("read vmlinuz-virt");
    let initrd = std::fs::read(&initrd_path).expect("read initramfs-virt");
    let out = Arc::new(Mutex::new(Vec::new()));
    let out_clone = out.clone();

    let (tx, rx) = std::sync::mpsc::channel::<Vec<u8>>();
    let handle = std::thread::spawn(move || {
        let hv = HvfHypervisor::new();
        boot_linux(
            &hv,
            &kernel,
            Some(&initrd),
            "console=ttyS0 earlyprintk=serial,ttyS0 nokaslr",
            Box::new(SharedBuf(out_clone)),
            Some(&rx),
        )
    });

    // Wait up to 20s for "Alpine Init", then send `poweroff -f\n` to the recovery shell or finish.
    let start = std::time::Instant::now();
    let mut saw_init = false;
    while start.elapsed() < std::time::Duration::from_secs(20) {
        let text = String::from_utf8_lossy(&out.lock().unwrap()).into_owned();
        if text.contains("Alpine Init") {
            saw_init = true;
            break;
        }
        if handle.is_finished() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }

    // If we reached the recovery shell, send poweroff; otherwise just check early output.
    let _ = tx.send(b"poweroff -f\n".to_vec());
    if !saw_init {
        if let Ok(Err(VmmError::Hv(HvError::Denied))) = handle.join() {
            eprintln!("SKIP: HVF returned HV_DENIED (unsigned test binary)");
            return;
        }
        let text = String::from_utf8_lossy(&out.lock().unwrap()).into_owned();
        panic!("did not see 'Alpine Init' in serial output; got:\n{text}");
    }
    assert!(saw_init);
}

fn boot_disk_and_run(
    kernel: Vec<u8>,
    initrd: Vec<u8>,
    disk_path: std::path::PathBuf,
    commands: &str,
    marker: &str,
    timeout_secs: u64,
) -> Option<String> {
    let out = Arc::new(Mutex::new(Vec::new()));
    let out_clone = out.clone();
    let (tx, rx) = std::sync::mpsc::channel::<Vec<u8>>();
    let config = BootConfig {
        ram_size: 512 * 1024 * 1024,
        disk: Some(DiskConfig {
            path: disk_path,
            read_only: false,
        }),
        ..Default::default()
    };

    let handle = std::thread::spawn(move || {
        let hv = HvfHypervisor::new();
        boot_linux_with_config(
            &hv,
            &kernel,
            Some(&initrd),
            "console=ttyS0 earlyprintk=serial,ttyS0 nokaslr root=/dev/vda rootfstype=ext4 rw modules=ext4",
            &config,
            Box::new(SharedBuf(out_clone)),
            Some(&rx),
        )
    });

    let start = std::time::Instant::now();
    let mut sent = false;
    let mut saw_marker = false;
    while start.elapsed() < std::time::Duration::from_secs(timeout_secs) {
        let text = String::from_utf8_lossy(&out.lock().unwrap()).into_owned();
        if !sent && text.contains("Mounting root: ok.") && text.contains("~ #") {
            let _ = tx.send(commands.as_bytes().to_vec());
            sent = true;
        }
        if sent && text.contains(marker) {
            saw_marker = true;
            break;
        }
        if handle.is_finished() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }

    let _ = tx.send(b"\npoweroff -f\n".to_vec());
    match handle.join() {
        Ok(Err(VmmError::Hv(HvError::Denied))) => {
            eprintln!("SKIP: HVF returned HV_DENIED (unsigned test binary)");
            return None;
        }
        Ok(Err(e)) => panic!("boot_linux_with_config failed: {e}"),
        Err(_) => panic!("VM thread panicked"),
        Ok(Ok(_)) => {}
    }
    let text = String::from_utf8_lossy(&out.lock().unwrap()).into_owned();
    assert!(
        saw_marker,
        "did not observe marker '{marker}' in output:\n{text}"
    );
    Some(text)
}

#[test]
fn hvf_virtio_blk_persists_across_reboot() {
    let _guard = VM_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let hv = HvfHypervisor::new();
    if !hv.is_supported() {
        eprintln!("SKIP: Hypervisor.framework not supported");
        return;
    }

    let manifest = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    let alpine_dir = manifest.join("../../target/alpine");
    let kernel_path = alpine_dir.join("vmlinuz-virt");
    let initrd_path = alpine_dir.join("initramfs-ext4");
    let disk_src = alpine_dir.join("disk.img");
    if !kernel_path.exists() || !initrd_path.exists() || !disk_src.exists() {
        eprintln!("SKIP: run scripts/fetch-test-kernel.sh and scripts/make-test-disk.sh first");
        return;
    }

    let kernel = std::fs::read(&kernel_path).unwrap();
    let initrd = std::fs::read(&initrd_path).unwrap();
    let tmp_disk =
        std::env::temp_dir().join(format!("amulator_persist_{}.img", std::process::id()));
    std::fs::copy(&disk_src, &tmp_disk).unwrap();

    let first = boot_disk_and_run(
        kernel.clone(),
        initrd.clone(),
        tmp_disk.clone(),
        "\nmount -o remount,rw / && echo amulator-persist-ok > /root/persist.txt && sync && printf 'WRITE_' && echo 'DONE'\n",
        "WRITE_DONE",
        25,
    );
    if first.is_none() {
        let _ = std::fs::remove_file(&tmp_disk);
        return;
    }

    let second = boot_disk_and_run(
        kernel,
        initrd,
        tmp_disk.clone(),
        "\ncat /root/persist.txt\n",
        "amulator-persist-ok",
        25,
    );
    let _ = std::fs::remove_file(&tmp_disk);
    if let Some(text) = second {
        assert!(text.contains("amulator-persist-ok"));
    }
}

#[test]
fn hvf_virtio_blk_dd_100mb_checksum() {
    let _guard = VM_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let hv = HvfHypervisor::new();
    if !hv.is_supported() {
        eprintln!("SKIP: Hypervisor.framework not supported");
        return;
    }

    let manifest = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    let alpine_dir = manifest.join("../../target/alpine");
    let kernel_path = alpine_dir.join("vmlinuz-virt");
    let initrd_path = alpine_dir.join("initramfs-ext4");
    let disk_src = alpine_dir.join("disk.img");
    if !kernel_path.exists() || !initrd_path.exists() || !disk_src.exists() {
        eprintln!("SKIP: run scripts/fetch-test-kernel.sh and scripts/make-test-disk.sh first");
        return;
    }

    let kernel = std::fs::read(&kernel_path).unwrap();
    let initrd = std::fs::read(&initrd_path).unwrap();
    let tmp_disk = std::env::temp_dir().join(format!("amulator_dd100m_{}.img", std::process::id()));
    std::fs::copy(&disk_src, &tmp_disk).unwrap();

    let cmd = concat!(
        "\nmount -o remount,rw / && ",
        "dd if=/dev/urandom of=/root/blob100m bs=1M count=100 && sync && ",
        "sha256sum /root/blob100m && ",
        "echo 3 > /proc/sys/vm/drop_caches && ",
        "sha256sum /root/blob100m && ",
        "printf 'DD_CHECKSUM_' && echo 'OK'\n"
    );
    let res = boot_disk_and_run(kernel, initrd, tmp_disk.clone(), cmd, "DD_CHECKSUM_OK", 90);
    let _ = std::fs::remove_file(&tmp_disk);
    let Some(text) = res else {
        return;
    };

    let hashes: Vec<&str> = text
        .lines()
        .filter_map(|line| {
            let trimmed = line.trim();
            trimmed
                .strip_suffix("/root/blob100m")
                .map(str::trim)
                .filter(|h| h.len() == 64 && h.chars().all(|c| c.is_ascii_hexdigit()))
        })
        .collect();
    assert_eq!(
        hashes.len(),
        2,
        "expected 2 sha256sum lines, got: {hashes:?}"
    );
    assert_eq!(hashes[0], hashes[1], "100MB write/read checksum mismatch");
}

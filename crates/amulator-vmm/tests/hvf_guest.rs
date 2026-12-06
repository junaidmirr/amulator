use std::io::Write;
use std::sync::{Arc, Mutex};

use amulator_hv::{HvError, HvfHypervisor, Hypervisor};
use amulator_net::PortForward;
use amulator_vmm::{
    boot_linux, boot_linux_with_config, run_hello_guest, BootConfig, DiskConfig, GpuMode,
    GuestMode, StopReason, TransportKind, VmmError,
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
    let _guard = VM_LOCK.lock().unwrap_or_else(|e| e.into_inner());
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
    let _guard = VM_LOCK.lock().unwrap_or_else(|e| e.into_inner());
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
    let _guard = VM_LOCK.lock().unwrap_or_else(|e| e.into_inner());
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
    let _ = handle.join();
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
    boot_disk_with_opts(
        kernel,
        initrd,
        disk_path,
        TransportKind::Mmio,
        1,
        Vec::new(),
        commands,
        marker,
        timeout_secs,
        || {},
    )
}

#[allow(clippy::too_many_arguments)]
fn boot_disk_with_opts<F: FnOnce()>(
    kernel: Vec<u8>,
    initrd: Vec<u8>,
    disk_path: std::path::PathBuf,
    transport: TransportKind,
    cpus: u8,
    net_forwards: Vec<PortForward>,
    commands: &str,
    marker: &str,
    timeout_secs: u64,
    on_marker: F,
) -> Option<String> {
    let out = Arc::new(Mutex::new(Vec::new()));
    let out_clone = out.clone();
    let (tx, rx) = std::sync::mpsc::channel::<Vec<u8>>();
    let config = BootConfig {
        ram_size: 512 * 1024 * 1024,
        disks: vec![DiskConfig {
            path: disk_path,
            read_only: false,
        }],
        net_forwards,
        transport,
        cpus,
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
            on_marker();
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

#[test]
fn hvf_virtio_net_mmio_dhcp_ping_wget_and_forward() {
    use std::io::Read;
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
    let tmp_disk = std::env::temp_dir().join(format!("amulator_net_{}.img", std::process::id()));
    std::fs::copy(&disk_src, &tmp_disk).unwrap();

    let host_port = 15555u16;
    let fwd_body = Arc::new(Mutex::new(String::new()));
    let fwd_clone = fwd_body.clone();
    let cmd = concat!(
        "\nmodprobe af_packet && ip link set eth0 up && udhcpc -i eth0 -n -q && ",
        "ping -c 1 1.1.1.1 && wget -qO- http://example.com | head -n 1 && ",
        "(printf 'HTTP/1.0 200 OK\\r\\n\\r\\nhello-fwd\\n' | nc -l -p 5555 &) && ",
        "sleep 1 && printf 'NET_READY_' && echo 'OK'\n"
    );

    let res = boot_disk_with_opts(
        kernel,
        initrd,
        tmp_disk.clone(),
        TransportKind::Mmio,
        1,
        vec![PortForward {
            is_udp: false,
            host_port,
            guest_port: 5555,
        }],
        cmd,
        "NET_READY_OK",
        45,
        move || {
            if let Ok(mut stream) = std::net::TcpStream::connect(("127.0.0.1", host_port)) {
                let _ = stream.set_read_timeout(Some(std::time::Duration::from_secs(5)));
                let _ = stream.write_all(b"GET / HTTP/1.0\r\n\r\n");
                let mut s = String::new();
                let _ = stream.read_to_string(&mut s);
                *fwd_clone.lock().unwrap() = s;
            }
        },
    );
    let _ = std::fs::remove_file(&tmp_disk);
    let Some(text) = res else {
        return;
    };
    assert!(text.contains("10.0.2.15"), "DHCP failed:\n{text}");
    assert!(text.contains("1 packets received"), "ping failed:\n{text}");
    assert!(text.contains("Example Domain"), "wget failed:\n{text}");
    let body = fwd_body.lock().unwrap();
    assert!(
        body.contains("hello-fwd"),
        "port forward failed, got: {body:?}"
    );
}

#[test]
fn hvf_virtio_net_pci_dhcp_and_ping() {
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
    let tmp_disk = std::env::temp_dir().join(format!("amulator_pci_{}.img", std::process::id()));
    std::fs::copy(&disk_src, &tmp_disk).unwrap();

    let cmd = "\nmodprobe af_packet && ip link set eth0 up && udhcpc -i eth0 -n -q && ping -c 1 1.1.1.1 && printf 'PCI_NET_' && echo 'OK'\n";
    let res = boot_disk_with_opts(
        kernel,
        initrd,
        tmp_disk.clone(),
        TransportKind::Pci,
        1,
        Vec::new(),
        cmd,
        "PCI_NET_OK",
        40,
        || {},
    );
    let _ = std::fs::remove_file(&tmp_disk);
    let Some(text) = res else {
        return;
    };
    assert!(text.contains("10.0.2.15"), "PCI DHCP failed:\n{text}");
    assert!(
        text.contains("1 packets received"),
        "PCI ping failed:\n{text}"
    );
}

#[test]
fn hvf_smp_two_vcpus_stress() {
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
    let tmp_disk = std::env::temp_dir().join(format!("amulator_smp_{}.img", std::process::id()));
    std::fs::copy(&disk_src, &tmp_disk).unwrap();

    let cmd = concat!(
        "\necho NPROC=$(nproc) && ",
        "(dd if=/dev/zero bs=1M count=20 2>/dev/null | sha256sum >/dev/null &) && ",
        "(dd if=/dev/zero bs=1M count=20 2>/dev/null | sha256sum >/dev/null &) && ",
        "wait && printf 'STRESS_' && echo 'OK'\n"
    );
    let res = boot_disk_with_opts(
        kernel,
        initrd,
        tmp_disk.clone(),
        TransportKind::Mmio,
        2,
        Vec::new(),
        cmd,
        "STRESS_OK",
        40,
        || {},
    );
    let _ = std::fs::remove_file(&tmp_disk);
    let Some(text) = res else {
        return;
    };
    assert!(text.contains("NPROC=2"), "expected NPROC=2 in:\n{text}");
}

#[test]
fn hvf_alpine_ext4_exec_and_acpi_poweroff() {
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
    let tmp_disk = std::env::temp_dir().join(format!("amulator_ext4_{}.img", std::process::id()));
    std::fs::copy(&disk_src, &tmp_disk).unwrap();

    let poweroff_start = std::cell::Cell::new(None);
    let res = boot_disk_with_opts(
        kernel,
        initrd,
        tmp_disk.clone(),
        TransportKind::Mmio,
        1,
        Vec::new(),
        "\nls /; mount | grep vda; echo EXEC_DONE\n",
        "EXEC_DONE",
        25,
        || {
            poweroff_start.set(Some(std::time::Instant::now()));
        },
    );
    let _ = std::fs::remove_file(&tmp_disk);
    let Some(text) = res else {
        return;
    };
    if let Some(t0) = poweroff_start.get() {
        assert!(
            t0.elapsed() < std::time::Duration::from_secs(5),
            "poweroff -f took too long: {:?}",
            t0.elapsed()
        );
    }
    assert!(text.contains("bin"), "expected 'bin' in ls /:\n{text}");
    assert!(text.contains("etc"), "expected 'etc' in ls /:\n{text}");
    assert!(
        text.contains("/dev/vda on / type ext4"),
        "expected /dev/vda ext4 mount in:\n{text}"
    );
    assert!(
        text.contains("ACPI: PM: Preparing to enter system sleep state S5"),
        "expected ACPI S5 poweroff in:\n{text}"
    );
}

#[test]
fn hvf_android_x86_boots_to_adb_boot_completed() {
    use amulator_display::{DisplaySink, HeadlessDisplay};
    use amulator_vmm::boot_linux_with_display;

    let _guard = VM_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let hv = HvfHypervisor::new();
    if !hv.is_supported() {
        eprintln!("SKIP: Hypervisor.framework not supported");
        return;
    }

    let manifest = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    let android_dir = manifest.join("../../target/android");
    let kernel_path = android_dir.join("kernel");
    let initrd_path = android_dir.join("initrd.img");
    let iso_path = android_dir.join("android-x86_64-9.0-r2.iso");
    let data_src = android_dir.join("data.img");
    let make_data_script = manifest.join("../../scripts/make-data-disk.sh");
    if !kernel_path.exists() || !initrd_path.exists() || !iso_path.exists() {
        eprintln!("SKIP: run scripts/fetch-android-image.sh first");
        return;
    }

    let adb_bin = std::env::var_os("HOME")
        .map(|h| std::path::PathBuf::from(h).join("Library/Android/sdk/platform-tools/adb"))
        .filter(|p| p.exists())
        .or_else(|| {
            std::process::Command::new("adb")
                .arg("version")
                .output()
                .ok()
                .filter(|o| o.status.success())
                .map(|_| std::path::PathBuf::from("adb"))
        });
    let Some(adb) = adb_bin else {
        eprintln!("SKIP: adb binary not found");
        return;
    };

    let kernel = std::fs::read(&kernel_path).unwrap();
    let initrd = std::fs::read(&initrd_path).unwrap();
    let tmp_data =
        std::env::temp_dir().join(format!("amulator_android_data_{}.img", std::process::id()));
    let created_fresh = std::process::Command::new(&make_data_script)
        .arg(&tmp_data)
        .status()
        .is_ok_and(|s| s.success());
    if !created_fresh {
        if !data_src.exists() {
            eprintln!("SKIP: mke2fs unavailable and target/android/data.img missing");
            return;
        }
        std::fs::copy(&data_src, &tmp_data).unwrap();
    }

    let boot_once = |warm: bool| -> Option<(bool, f64, u64, (u32, u32))> {
        let out = Arc::new(Mutex::new(Vec::new()));
        let out_clone = out.clone();
        let (tx, rx) = std::sync::mpsc::channel::<Vec<u8>>();
        let sink = Arc::new(HeadlessDisplay::new());
        let sink_vmm = sink.clone();
        let config = BootConfig {
            ram_size: 2 * 1024 * 1024 * 1024,
            disks: vec![
                DiskConfig {
                    path: iso_path.clone(),
                    read_only: true,
                },
                DiskConfig {
                    path: tmp_data.clone(),
                    read_only: false,
                },
            ],
            net_forwards: vec![PortForward {
                host_port: 5555,
                guest_port: 5555,
                is_udp: false,
            }],
            transport: TransportKind::Pci,
            cpus: 2,
            ..Default::default()
        };

        let _ = std::process::Command::new(&adb)
            .args(["disconnect", "127.0.0.1:5555"])
            .output();

        let k = kernel.clone();
        let rd = initrd.clone();
        let handle = std::thread::spawn(move || {
            let hv = HvfHypervisor::new();
            boot_linux_with_display(
                &hv,
                &k,
                Some(&rd),
                "root=/dev/ram0 androidboot.selinux=permissive SRC=/ DATA=/dev/vdb HWACCEL=0 VIRT_WIFI=0 console=ttyS0 nokaslr",
                &config,
                Box::new(SharedBuf(out_clone)),
                Some(&rx),
                Some(sink_vmm),
                None,
            )
        });

        let start = std::time::Instant::now();
        let mut booted = false;
        while start.elapsed() < std::time::Duration::from_secs(180) {
            if handle.is_finished() {
                break;
            }
            let _ = std::process::Command::new(&adb)
                .args(["connect", "127.0.0.1:5555"])
                .output();
            if let Ok(res) = std::process::Command::new(&adb)
                .args([
                    "-s",
                    "127.0.0.1:5555",
                    "shell",
                    "getprop",
                    "sys.boot_completed",
                ])
                .output()
            {
                if String::from_utf8_lossy(&res.stdout).trim() == "1" {
                    booted = true;
                    break;
                }
            }
            std::thread::sleep(std::time::Duration::from_secs(2));
        }

        let boot_elapsed = start.elapsed();
        let mut cpu_delta = 0.0;
        let mut frames_after = 0;
        let mut size = (0, 0);

        if booted {
            if !warm {
                // First boot: wait until one-time dexopt/GMS setup settles (< 30% over 10s).
                let settle_start = std::time::Instant::now();
                while settle_start.elapsed() < std::time::Duration::from_secs(120) {
                    let c0 = process_cpu_secs();
                    std::thread::sleep(std::time::Duration::from_secs(10));
                    if process_cpu_secs() - c0 < 3.0 {
                        break;
                    }
                }
            } else {
                // Warm boot: wait 120s at home screen, then measure 30s idle CPU.
                std::thread::sleep(std::time::Duration::from_secs(120));
                let frames_at_idle = sink.frame_count();
                let cpu_before = process_cpu_secs();
                std::thread::sleep(std::time::Duration::from_secs(30));
                cpu_delta = process_cpu_secs() - cpu_before;
                frames_after = sink.frame_count();
                let fps = (frames_after.saturating_sub(frames_at_idle)) as f64 / 30.0;
                size = sink.last_size();
                eprintln!(
                    "Android warm boot_completed={booted} in {boot_elapsed:.2?}, idle_30s_cpu={cpu_delta:.2}s ({:.1}% of 1 core), display={}x{}, frames={frames_after}, fps={fps:.1}",
                    (cpu_delta / 30.0) * 100.0,
                    size.0,
                    size.1
                );
            }
        }

        let _ = tx.send(b"\npoweroff -f\n".to_vec());
        let res = handle.join();
        match res {
            Ok(Err(VmmError::Hv(HvError::Denied))) => return None,
            Ok(Err(e)) => panic!("boot_linux_with_display failed: {e}"),
            Err(_) => panic!("VM thread panicked"),
            Ok(Ok(_)) => {}
        }
        assert!(
            booted,
            "Android did not reach sys.boot_completed=1 within 180s; serial tail:\n{}",
            String::from_utf8_lossy(&out.lock().unwrap())
                .lines()
                .rev()
                .take(50)
                .collect::<Vec<_>>()
                .into_iter()
                .rev()
                .collect::<Vec<_>>()
                .join("\n")
        );
        Some((booted, cpu_delta, frames_after, size))
    };

    if boot_once(false).is_none() {
        let _ = std::fs::remove_file(&tmp_data);
        eprintln!("SKIP: HVF returned HV_DENIED (unsigned test binary)");
        return;
    }
    let Some((_, cpu_delta, frames_after, _)) = boot_once(true) else {
        let _ = std::fs::remove_file(&tmp_data);
        return;
    };
    let _ = std::fs::remove_file(&tmp_data);
    assert!(frames_after > 0, "expected virtio-gpu frames > 0");
    assert!(
        cpu_delta < 6.0,
        "warm idle CPU time grew by {cpu_delta:.2}s in 30s (>= 20% of one core)"
    );
}

#[test]
fn android_x86_boots_with_virgl_renderer() {
    use amulator_display::{DisplaySink, HeadlessDisplay};
    use amulator_vmm::boot_linux_with_display;

    let _guard = VM_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let hv = HvfHypervisor::new();
    if !hv.is_supported() {
        eprintln!("SKIP: Hypervisor.framework not supported");
        return;
    }

    let manifest = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    let android_dir = manifest.join("../../target/android");
    let kernel_path = android_dir.join("kernel");
    let initrd_path = android_dir.join("initrd.img");
    let iso_path = android_dir.join("android-x86_64-9.0-r2.iso");
    let data_src = android_dir.join("data.img");
    let Some(adb) = find_adb_for_test() else {
        eprintln!("SKIP: adb not present");
        return;
    };
    if !kernel_path.exists() || !initrd_path.exists() || !iso_path.exists() || !data_src.exists() {
        eprintln!("SKIP: Android-x86 VirGL assets not present");
        return;
    }

    let kernel = std::fs::read(&kernel_path).unwrap();
    let initrd = std::fs::read(&initrd_path).unwrap();
    let tmp_data =
        std::env::temp_dir().join(format!("amulator_android_virgl_{}.img", std::process::id()));
    std::fs::copy(&data_src, &tmp_data).expect("copy data.img for virgl test");

    let out = Arc::new(Mutex::new(Vec::new()));
    let out_clone = out.clone();
    let (tx, rx) = std::sync::mpsc::channel::<Vec<u8>>();
    let sink = Arc::new(HeadlessDisplay::new());
    let sink_vmm: Arc<dyn DisplaySink> = sink.clone();

    let config = BootConfig {
        ram_size: 2 * 1024 * 1024 * 1024,
        disks: vec![
            DiskConfig {
                path: iso_path,
                read_only: true,
            },
            DiskConfig {
                path: tmp_data.clone(),
                read_only: false,
            },
        ],
        net_forwards: vec![PortForward {
            host_port: 5555,
            guest_port: 5555,
            is_udp: false,
        }],
        transport: TransportKind::Pci,
        cpus: 2,
        gpu_mode: GpuMode::Virgl,
        ..Default::default()
    };

    let _ = std::process::Command::new(&adb)
        .args(["disconnect", "127.0.0.1:5555"])
        .output();

    let handle = std::thread::spawn(move || {
        let hv = HvfHypervisor::new();
        boot_linux_with_display(
            &hv,
            &kernel,
            Some(&initrd),
            "root=/dev/ram0 androidboot.selinux=permissive SRC=/ DATA=/dev/vdb HWACCEL=1 VIRT_WIFI=0 console=ttyS0 nokaslr",
            &config,
            Box::new(SharedBuf(out_clone)),
            Some(&rx),
            Some(sink_vmm),
            None,
        )
    });

    let start = std::time::Instant::now();
    let mut booted = false;
    while start.elapsed() < std::time::Duration::from_secs(180) {
        if handle.is_finished() {
            break;
        }
        let _ = std::process::Command::new(&adb)
            .args(["connect", "127.0.0.1:5555"])
            .output();
        if let Ok(res) = std::process::Command::new(&adb)
            .args([
                "-s",
                "127.0.0.1:5555",
                "shell",
                "getprop",
                "sys.boot_completed",
            ])
            .output()
        {
            if String::from_utf8_lossy(&res.stdout).trim() == "1" {
                booted = true;
                break;
            }
        }
        std::thread::sleep(std::time::Duration::from_secs(2));
    }

    let mut gles_line = String::new();
    if booted {
        if let Ok(res) = std::process::Command::new(&adb)
            .args([
                "-s",
                "127.0.0.1:5555",
                "shell",
                "dumpsys SurfaceFlinger | grep -E 'GLES:|renderer'",
            ])
            .output()
        {
            gles_line = String::from_utf8_lossy(&res.stdout).trim().to_string();
        }
    }

    let _ = tx.send(b"\npoweroff -f\n".to_vec());
    let res = handle.join();
    let _ = std::fs::remove_file(&tmp_data);
    match res {
        Ok(Err(VmmError::Hv(HvError::Denied))) => {
            eprintln!("SKIP: HVF returned HV_DENIED (unsigned test binary)");
            return;
        }
        Ok(Err(e)) => panic!("boot_linux_with_display failed: {e}"),
        Err(_) => panic!("VM thread panicked"),
        Ok(Ok(_)) => {}
    }

    assert!(booted, "Android VirGL did not reach sys.boot_completed=1");
    assert!(
        gles_line.contains("virgl") && !gles_line.contains("SwiftShader"),
        "expected SurfaceFlinger GLES to use virgl (not SwiftShader), got: {gles_line:?}"
    );
}

#[test]
fn hvf_snapshot_alpine_roundtrip() {
    run_alpine_snapshot_roundtrip(256 * 1024 * 1024, "256m");
}

#[test]
fn hvf_snapshot_alpine_4g_roundtrip() {
    run_alpine_snapshot_roundtrip(4 * 1024 * 1024 * 1024, "4g");
}

fn run_alpine_snapshot_roundtrip(ram_size: usize, tag: &str) {
    let _guard = VM_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let hv = HvfHypervisor::new();
    if !hv.is_supported() {
        eprintln!("SKIP: Hypervisor.framework not supported");
        return;
    }
    let manifest = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    let alpine_dir = manifest.join("../../target/alpine");
    let kernel_path = alpine_dir.join("vmlinuz-virt");
    let initrd_path = alpine_dir.join("initramfs-virt");
    if !kernel_path.exists() || !initrd_path.exists() {
        eprintln!("SKIP: Alpine test kernel not found");
        return;
    }

    let kernel = std::fs::read(&kernel_path).unwrap();
    let initrd = std::fs::read(&initrd_path).unwrap();
    let sock = std::env::temp_dir().join(format!(
        "amulator_alp_snap_{tag}_{}.sock",
        std::process::id()
    ));
    let snap_dir =
        std::env::temp_dir().join(format!("amulator_alp_snapdir_{tag}_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&snap_dir);

    let out = Arc::new(Mutex::new(Vec::new()));
    let out_c = out.clone();
    let (_tx, rx) = std::sync::mpsc::channel::<Vec<u8>>();
    let sock_c = sock.clone();
    let k_c = kernel.clone();
    let rd_c = initrd.clone();
    let h = std::thread::spawn(move || {
        let hv = HvfHypervisor::new();
        let cfg = BootConfig {
            ram_size,
            cpus: 2,
            control_socket: Some(sock_c),
            ..Default::default()
        };
        boot_linux_with_config(
            &hv,
            &k_c,
            Some(&rd_c),
            "console=ttyS0 earlyprintk=serial,ttyS0 nokaslr",
            &cfg,
            Box::new(SharedBuf(out_c)),
            Some(&rx),
        )
    });

    let t0 = std::time::Instant::now();
    let mut ready = false;
    while t0.elapsed() < std::time::Duration::from_secs(20) {
        if String::from_utf8_lossy(&out.lock().unwrap()).contains("Alpine Init") {
            ready = true;
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    assert!(ready, "Alpine did not boot");
    std::thread::sleep(std::time::Duration::from_millis(300));

    {
        use std::io::{BufRead, BufReader, Write};
        use std::os::unix::net::UnixStream;
        let mut s = UnixStream::connect(&sock).unwrap();
        writeln!(s, "save {}", snap_dir.display()).unwrap();
        let mut line = String::new();
        BufReader::new(&s).read_line(&mut line).unwrap();
        assert!(line.starts_with("OK saved"), "save failed: {line}");
        writeln!(s, "quit").unwrap();
    }
    let _ = h.join();

    // Now restore and verify shell responds on serial!
    let out2 = Arc::new(Mutex::new(Vec::new()));
    let out2_c = out2.clone();
    let (tx2, rx2) = std::sync::mpsc::channel::<Vec<u8>>();
    let sock2 = std::env::temp_dir().join(format!(
        "amulator_alp_snap2_{tag}_{}.sock",
        std::process::id()
    ));
    let sock2_c = sock2.clone();
    let snap_c = snap_dir.clone();
    let h2 = std::thread::spawn(move || {
        let hv = HvfHypervisor::new();
        let cfg = BootConfig {
            ram_size,
            cpus: 2,
            control_socket: Some(sock2_c),
            restore_from: Some(snap_c),
            ..Default::default()
        };
        boot_linux_with_config(
            &hv,
            &[],
            None,
            "",
            &cfg,
            Box::new(SharedBuf(out2_c)),
            Some(&rx2),
        )
    });

    std::thread::sleep(std::time::Duration::from_millis(500));
    let _ = tx2.send(b"\necho ALP_SNAP_OK\n".to_vec());
    let t1 = std::time::Instant::now();
    let mut saw_echo = false;
    while t1.elapsed() < std::time::Duration::from_secs(10) {
        if String::from_utf8_lossy(&out2.lock().unwrap()).contains("ALP_SNAP_OK") {
            saw_echo = true;
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    let _ = tx2.send(b"poweroff -f\n".to_vec());
    if let Ok(mut s) = std::os::unix::net::UnixStream::connect(&sock2) {
        use std::io::Write;
        let _ = writeln!(s, "quit");
    }
    let h2_res = h2.join();
    eprintln!("h2 result: {h2_res:?}");
    let text2 = String::from_utf8_lossy(&out2.lock().unwrap()).into_owned();
    let _ = std::fs::remove_dir_all(&snap_dir);
    assert!(
        saw_echo,
        "Restored Alpine did not respond on serial! output:\n{text2}"
    );
}

#[test]
fn hvf_snapshot_20_cycles_and_fuzz_reject() {
    let _guard = VM_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let hv = HvfHypervisor::new();
    if !hv.is_supported() {
        eprintln!("SKIP: Hypervisor.framework not supported");
        return;
    }
    let manifest = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    let alpine_dir = manifest.join("../../target/alpine");
    let kernel_path = alpine_dir.join("vmlinuz-virt");
    let initrd_path = alpine_dir.join("initramfs-virt");
    if !kernel_path.exists() || !initrd_path.exists() {
        eprintln!("SKIP: Alpine test kernel not found");
        return;
    }
    let kernel = std::fs::read(&kernel_path).unwrap();
    let initrd = std::fs::read(&initrd_path).unwrap();
    let pid = std::process::id();
    let snap_a = std::env::temp_dir().join(format!("amulator_20c_a_{pid}"));
    let snap_b = std::env::temp_dir().join(format!("amulator_20c_b_{pid}"));
    let sock = std::env::temp_dir().join(format!("amulator_20c_{pid}.sock"));
    let _ = std::fs::remove_dir_all(&snap_a);
    let _ = std::fs::remove_dir_all(&snap_b);

    // Initial boot to Alpine Init, then save snap_a.
    {
        let out = Arc::new(Mutex::new(Vec::new()));
        let out_c = out.clone();
        let (_tx, rx) = std::sync::mpsc::channel::<Vec<u8>>();
        let sock_c = sock.clone();
        let h = std::thread::spawn(move || {
            let hv = HvfHypervisor::new();
            let cfg = BootConfig {
                ram_size: 256 * 1024 * 1024,
                cpus: 2,
                control_socket: Some(sock_c),
                ..Default::default()
            };
            boot_linux_with_config(
                &hv,
                &kernel,
                Some(&initrd),
                "console=ttyS0 earlyprintk=serial,ttyS0 nokaslr",
                &cfg,
                Box::new(SharedBuf(out_c)),
                Some(&rx),
            )
        });
        let t0 = std::time::Instant::now();
        while t0.elapsed() < std::time::Duration::from_secs(20) {
            if String::from_utf8_lossy(&out.lock().unwrap()).contains("Alpine Init") {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        std::thread::sleep(std::time::Duration::from_millis(200));
        {
            use std::io::{BufRead, BufReader, Write};
            use std::os::unix::net::UnixStream;
            let mut s = UnixStream::connect(&sock).unwrap();
            writeln!(s, "save {}", snap_a.display()).unwrap();
            let mut line = String::new();
            BufReader::new(&s).read_line(&mut line).unwrap();
            assert!(line.starts_with("OK saved"), "initial save failed: {line}");
            writeln!(s, "quit").unwrap();
        }
        let _ = h.join();
    }

    // 20 consecutive restore -> verify serial -> save -> quit cycles.
    let mut cur_snap = snap_a.clone();
    let mut next_snap = snap_b.clone();
    for cycle in 0..20 {
        let out = Arc::new(Mutex::new(Vec::new()));
        let out_c = out.clone();
        let (tx, rx) = std::sync::mpsc::channel::<Vec<u8>>();
        let sock_c = sock.clone();
        let restore_c = cur_snap.clone();
        let h = std::thread::spawn(move || {
            let hv = HvfHypervisor::new();
            let cfg = BootConfig {
                ram_size: 256 * 1024 * 1024,
                cpus: 2,
                control_socket: Some(sock_c),
                restore_from: Some(restore_c),
                ..Default::default()
            };
            boot_linux_with_config(
                &hv,
                &[],
                None,
                "",
                &cfg,
                Box::new(SharedBuf(out_c)),
                Some(&rx),
            )
        });
        std::thread::sleep(std::time::Duration::from_millis(150));
        let tag = format!("CYCLE_{cycle}_OK");
        let _ = tx.send(format!("\necho {tag}\n").into_bytes());
        let t0 = std::time::Instant::now();
        let mut ok = false;
        while t0.elapsed() < std::time::Duration::from_secs(10) {
            if String::from_utf8_lossy(&out.lock().unwrap()).contains(&tag) {
                ok = true;
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(25));
        }
        assert!(ok, "cycle {cycle} did not respond on serial");
        {
            use std::io::{BufRead, BufReader, Write};
            use std::os::unix::net::UnixStream;
            let mut s = UnixStream::connect(&sock).unwrap();
            writeln!(s, "save {}", next_snap.display()).unwrap();
            let mut line = String::new();
            BufReader::new(&s).read_line(&mut line).unwrap();
            assert!(
                line.starts_with("OK saved"),
                "cycle {cycle} save failed: {line}"
            );
            writeln!(s, "quit").unwrap();
        }
        assert!(h.join().is_ok(), "cycle {cycle} VM panicked");
        std::mem::swap(&mut cur_snap, &mut next_snap);
    }

    // Fuzz-style rejection tests: truncated, wrong version, corrupt payload, missing ram.bin.
    let orig_state = std::fs::read(cur_snap.join("state.amsnap")).unwrap();
    let bad_dir = std::env::temp_dir().join(format!("amulator_bad_snap_{pid}"));
    let _ = std::fs::remove_dir_all(&bad_dir);
    std::fs::create_dir_all(&bad_dir).unwrap();

    // 1) Truncated state.amsnap
    std::fs::write(
        bad_dir.join("state.amsnap"),
        &orig_state[..orig_state.len() / 2],
    )
    .unwrap();
    let res = boot_linux_with_config(
        &hv,
        &[],
        None,
        "",
        &BootConfig {
            restore_from: Some(bad_dir.clone()),
            ..Default::default()
        },
        Box::new(std::io::sink()),
        None,
    );
    assert!(res.is_err(), "truncated snapshot must be rejected");

    // 2) Wrong version
    let mut bad_ver = orig_state.clone();
    bad_ver[8..12].copy_from_slice(&99u32.to_le_bytes());
    std::fs::write(bad_dir.join("state.amsnap"), &bad_ver).unwrap();
    let res = boot_linux_with_config(
        &hv,
        &[],
        None,
        "",
        &BootConfig {
            restore_from: Some(bad_dir.clone()),
            ..Default::default()
        },
        Box::new(std::io::sink()),
        None,
    );
    assert!(res.is_err(), "wrong-version snapshot must be rejected");

    // 3) Corrupt byte in payload
    let mut bad_crc = orig_state.clone();
    let last = bad_crc.len() - 1;
    bad_crc[last] ^= 0xaa;
    std::fs::write(bad_dir.join("state.amsnap"), &bad_crc).unwrap();
    let res = boot_linux_with_config(
        &hv,
        &[],
        None,
        "",
        &BootConfig {
            restore_from: Some(bad_dir.clone()),
            ..Default::default()
        },
        Box::new(std::io::sink()),
        None,
    );
    assert!(res.is_err(), "corrupt snapshot must be rejected");

    // 4) Valid state.amsnap with truncated ram.bin
    std::fs::write(bad_dir.join("state.amsnap"), &orig_state).unwrap();
    std::fs::write(bad_dir.join("ram.bin"), b"short").unwrap();
    let res = boot_linux_with_config(
        &hv,
        &[],
        None,
        "",
        &BootConfig {
            restore_from: Some(bad_dir.clone()),
            ..Default::default()
        },
        Box::new(std::io::sink()),
        None,
    );
    assert!(res.is_err(), "truncated ram.bin must be rejected");

    let _ = std::fs::remove_dir_all(&snap_a);
    let _ = std::fs::remove_dir_all(&snap_b);
    let _ = std::fs::remove_dir_all(&bad_dir);
    let _ = std::fs::remove_file(&sock);
}

#[test]
fn hvf_tsc_save_restore_preserves_rdtsc() {
    use amulator_hv::{MemPerm, Reg, Vcpu, Vm, VmExit};

    let _guard = VM_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let hv = HvfHypervisor::new();
    // Guest code: rdtsc (0f 31), hlt (f4)
    let code: [u8; 3] = [0x0f, 0x31, 0xf4];

    let alloc_page = |code: &[u8]| -> *mut u8 {
        // SAFETY: anonymous private RW mapping of one 16 KiB region.
        let p = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                0x10000,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_ANON | libc::MAP_PRIVATE,
                -1,
                0,
            )
        };
        assert_ne!(p, libc::MAP_FAILED);
        // SAFETY: `p` has 0x10000 bytes; 0x1000 + code.len() is in bounds.
        unsafe {
            std::ptr::copy_nonoverlapping(code.as_ptr(), p.cast::<u8>().add(0x1000), code.len());
        }
        p.cast::<u8>()
    };

    let (snap, rdtsc_before) = {
        let mut vm = hv.create_vm().unwrap();
        let mem = alloc_page(&code);
        // SAFETY: `mem` outlives `vm` in this block and is page-aligned.
        unsafe {
            vm.map_memory(
                mem,
                0,
                0x10000,
                MemPerm::READ | MemPerm::WRITE | MemPerm::EXEC,
            )
            .unwrap();
        }
        let mut vcpu = vm.create_vcpu().unwrap();
        vcpu.configure_real_mode().unwrap();
        vcpu.write_reg(Reg::Rip, 0x1000).unwrap();
        loop {
            match vcpu.run().unwrap() {
                VmExit::Hlt { .. } => break,
                _ => continue,
            }
        }
        let eax = vcpu.read_reg(Reg::Rax).unwrap() & 0xffff_ffff;
        let edx = vcpu.read_reg(Reg::Rdx).unwrap() & 0xffff_ffff;
        let rdtsc = (edx << 32) | eax;
        let snap = vcpu.save_state().unwrap();
        drop(vcpu);
        drop(vm);
        // SAFETY: `mem` was allocated via `mmap` with size 0x10000.
        unsafe { libc::munmap(mem.cast(), 0x10000) };
        (snap, rdtsc)
    };

    eprintln!(
        "save: rdtsc_before={} snap.guest_tsc={} diff={}",
        rdtsc_before,
        snap.guest_tsc,
        snap.guest_tsc as i128 - rdtsc_before as i128
    );

    let mut vm2 = hv.create_vm().unwrap();
    let mem2 = alloc_page(&code);
    // SAFETY: `mem2` outlives `vm2` and is page-aligned.
    unsafe {
        vm2.map_memory(
            mem2,
            0,
            0x10000,
            MemPerm::READ | MemPerm::WRITE | MemPerm::EXEC,
        )
        .unwrap();
    }
    let mut vcpu2 = vm2.create_vcpu().unwrap();
    vcpu2.configure_real_mode().unwrap();
    vcpu2.restore_state(&snap).unwrap();
    vcpu2.write_reg(Reg::Rip, 0x1000).unwrap();
    loop {
        match vcpu2.run().unwrap() {
            VmExit::Hlt { .. } => break,
            _ => continue,
        }
    }
    let eax = vcpu2.read_reg(Reg::Rax).unwrap() & 0xffff_ffff;
    let edx = vcpu2.read_reg(Reg::Rdx).unwrap() & 0xffff_ffff;
    let rdtsc_after = (edx << 32) | eax;
    drop(vcpu2);
    drop(vm2);
    // SAFETY: `mem2` was allocated via `mmap` with size 0x10000.
    unsafe { libc::munmap(mem2.cast(), 0x10000) };
    eprintln!(
        "restore: rdtsc_after={} diff_from_before={}",
        rdtsc_after,
        rdtsc_after as i128 - rdtsc_before as i128
    );
    assert!(
        rdtsc_after >= rdtsc_before,
        "guest rdtsc went backwards: before={rdtsc_before} after={rdtsc_after}"
    );
    assert!(
        rdtsc_after - rdtsc_before < 120_000_000_000,
        "guest rdtsc jumped too far: before={rdtsc_before} after={rdtsc_after}"
    );
}

fn find_signed_amulator_bin() -> Option<std::path::PathBuf> {
    let manifest = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    for rel in [
        "../../target/release/amulator",
        "../../target/debug/amulator",
    ] {
        let p = manifest.join(rel);
        if p.exists() {
            return Some(p);
        }
    }
    None
}

fn find_adb_for_test() -> Option<std::path::PathBuf> {
    std::env::var_os("HOME")
        .map(|h| std::path::PathBuf::from(h).join("Library/Android/sdk/platform-tools/adb"))
        .filter(|p| p.exists())
        .or_else(|| {
            std::process::Command::new("adb")
                .arg("version")
                .output()
                .ok()
                .filter(|o| o.status.success())
                .map(|_| std::path::PathBuf::from("adb"))
        })
}

fn parse_restore_total_ms(stderr: &str) -> Option<f64> {
    for line in stderr.lines() {
        if let Some(pos) = line.find("total_pre_run=") {
            let rest = &line[pos + "total_pre_run=".len()..];
            if let Some(end) = rest.find("ms") {
                if let Ok(v) = rest[..end].parse::<f64>() {
                    return Some(v);
                }
            }
        }
    }
    None
}

#[test]
fn hvf_android_run_quick_e2e() {
    let _guard = VM_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let hv = HvfHypervisor::new();
    if !hv.is_supported() {
        eprintln!("SKIP: Hypervisor.framework not supported");
        return;
    }
    let Some(bin) = find_signed_amulator_bin() else {
        eprintln!("SKIP: build and sign target/release/amulator first");
        return;
    };
    let Some(adb) = find_adb_for_test() else {
        eprintln!("SKIP: adb not found");
        return;
    };
    let manifest = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    let android_dir = manifest.join("../../target/android");
    for f in [
        "kernel",
        "initrd.img",
        "android-x86_64-9.0-r2.iso",
        "data.img",
    ] {
        if !android_dir.join(f).exists() {
            eprintln!("SKIP: missing target/android/{f}");
            return;
        }
    }

    let tmp_root = std::env::temp_dir().join(format!("amulator_run_quick_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp_root);
    let tmp_assets = tmp_root.join("android");
    let tmp_home = tmp_root.join("home");
    std::fs::create_dir_all(&tmp_assets).unwrap();
    std::fs::create_dir_all(&tmp_home).unwrap();
    for f in ["kernel", "initrd.img", "android-x86_64-9.0-r2.iso"] {
        std::os::unix::fs::symlink(
            std::fs::canonicalize(android_dir.join(f)).unwrap(),
            tmp_assets.join(f),
        )
        .unwrap();
    }
    std::fs::copy(android_dir.join("data.img"), tmp_assets.join("data.img")).unwrap();

    let sock = tmp_root.join("ctrl.sock");
    let adb_dir = adb.parent().map(|p| p.to_path_buf());
    let path_env = match (adb_dir, std::env::var_os("PATH")) {
        (Some(d), Some(p)) => format!("{}:{}", d.display(), p.to_string_lossy()),
        (Some(d), None) => d.display().to_string(),
        (None, Some(p)) => p.to_string_lossy().into_owned(),
        (None, None) => String::new(),
    };

    // Run 1: cold boot with --quick -> auto-saves default snapshot.
    let mut child1 = std::process::Command::new(&bin)
        .args([
            "run",
            "--quick",
            "--headless",
            "--dir",
            tmp_assets.to_str().unwrap(),
            "--control",
            sock.to_str().unwrap(),
        ])
        .env("HOME", &tmp_home)
        .env("PATH", &path_env)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("spawn amulator run (cold)");

    let snap_state = tmp_home.join(".amulator/snapshots/default/state.amsnap");
    let t0 = std::time::Instant::now();
    while !snap_state.exists() && t0.elapsed().as_secs() < 150 {
        std::thread::sleep(std::time::Duration::from_millis(500));
    }
    assert!(
        snap_state.exists(),
        "amulator run --quick did not auto-save default snapshot within 150s"
    );
    std::thread::sleep(std::time::Duration::from_secs(1));
    if let Ok(mut s) = std::os::unix::net::UnixStream::connect(&sock) {
        let _ = writeln!(s, "quit");
    }
    let _ = child1.kill();
    let _ = child1.wait();

    // Run 2: warm restore via `amulator run --quick`.
    let t_restore = std::time::Instant::now();
    let mut child2 = std::process::Command::new(&bin)
        .args([
            "run",
            "--quick",
            "--headless",
            "--dir",
            tmp_assets.to_str().unwrap(),
            "--control",
            sock.to_str().unwrap(),
        ])
        .env("HOME", &tmp_home)
        .env("PATH", &path_env)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("spawn amulator run (restore)");

    let mut adb_ready_s = None;
    while t_restore.elapsed().as_secs() < 15 {
        let _ = std::process::Command::new(&adb)
            .args(["connect", "127.0.0.1:5555"])
            .output();
        let ok = std::process::Command::new(&adb)
            .args(["-s", "127.0.0.1:5555", "shell", "echo", "ok"])
            .output()
            .ok()
            .is_some_and(|o| String::from_utf8_lossy(&o.stdout).trim() == "ok");
        if ok {
            adb_ready_s = Some(t_restore.elapsed().as_secs_f64());
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    let _ = child2.kill();
    let out2 = child2.wait_with_output().unwrap();
    let stderr2 = String::from_utf8_lossy(&out2.stderr);
    let pre_ms = parse_restore_total_ms(&stderr2).unwrap_or(0.0);
    let adb_s = adb_ready_s.expect("amulator run --quick restore did not reach ADB within 15s");
    eprintln!(
        "hvf_android_run_quick_e2e: first_frame(total_pre_run)={pre_ms:.1}ms adb_ready={adb_s:.3}s"
    );
    assert!(adb_s < 5.0, "ADB restore took too long: {adb_s:.3}s");

    let _ = std::fs::remove_dir_all(&tmp_root);
}

#[test]
fn hvf_android_20_restore_cycles() {
    let _guard = VM_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let hv = HvfHypervisor::new();
    if !hv.is_supported() {
        eprintln!("SKIP: Hypervisor.framework not supported");
        return;
    }
    let Some(bin) = find_signed_amulator_bin() else {
        eprintln!("SKIP: build and sign target/release/amulator first");
        return;
    };
    let Some(adb) = find_adb_for_test() else {
        eprintln!("SKIP: adb not found");
        return;
    };
    let manifest = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    let android_dir = manifest.join("../../target/android");
    let iso_path = android_dir.join("android-x86_64-9.0-r2.iso");
    for f in [
        "kernel",
        "initrd.img",
        "android-x86_64-9.0-r2.iso",
        "data.img",
    ] {
        if !android_dir.join(f).exists() {
            eprintln!("SKIP: missing target/android/{f}");
            return;
        }
    }

    let tmp_root = std::env::temp_dir().join(format!("amulator_20_cycles_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp_root);
    let tmp_assets = tmp_root.join("android");
    let tmp_home = tmp_root.join("home");
    std::fs::create_dir_all(&tmp_assets).unwrap();
    std::fs::create_dir_all(&tmp_home).unwrap();
    for f in ["kernel", "initrd.img", "android-x86_64-9.0-r2.iso"] {
        std::os::unix::fs::symlink(
            std::fs::canonicalize(android_dir.join(f)).unwrap(),
            tmp_assets.join(f),
        )
        .unwrap();
    }
    std::fs::copy(android_dir.join("data.img"), tmp_assets.join("data.img")).unwrap();
    let sock = tmp_root.join("ctrl.sock");
    let adb_dir = adb.parent().map(|p| p.to_path_buf());
    let path_env = match (adb_dir, std::env::var_os("PATH")) {
        (Some(d), Some(p)) => format!("{}:{}", d.display(), p.to_string_lossy()),
        (Some(d), None) => d.display().to_string(),
        (None, Some(p)) => p.to_string_lossy().into_owned(),
        (None, None) => String::new(),
    };
    let mut saver = std::process::Command::new(&bin)
        .args([
            "run",
            "--quick",
            "--headless",
            "--dir",
            tmp_assets.to_str().unwrap(),
            "--control",
            sock.to_str().unwrap(),
        ])
        .env("HOME", &tmp_home)
        .env("PATH", &path_env)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("spawn amulator run to create fresh snapshot");
    let snap_dir = tmp_home.join(".amulator/snapshots/default");
    let t_save = std::time::Instant::now();
    while !snap_dir.join("state.amsnap").exists() && t_save.elapsed().as_secs() < 150 {
        std::thread::sleep(std::time::Duration::from_millis(500));
    }
    assert!(
        snap_dir.join("state.amsnap").exists(),
        "failed to create fresh Android snapshot within 150s"
    );
    std::thread::sleep(std::time::Duration::from_secs(1));
    if let Ok(mut s) = std::os::unix::net::UnixStream::connect(&sock) {
        let _ = writeln!(s, "quit");
    }
    let _ = saver.kill();
    let _ = saver.wait();

    let tmp_data = tmp_root.join("restore_data.img");
    let mut pre_ms_all = Vec::with_capacity(20);
    let mut adb_s_all = Vec::with_capacity(20);

    for cycle in 1..=20 {
        let t0 = std::time::Instant::now();
        let mut child = std::process::Command::new(&bin)
            .args([
                "boot",
                "--restore",
                snap_dir.to_str().unwrap(),
                "--headless",
                "--disk",
                &format!("{}:ro", iso_path.display()),
                "--disk",
                tmp_data.to_str().unwrap(),
                "--forward",
                "tcp:5558-:5555",
            ])
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .expect("spawn amulator boot --restore");

        let mut adb_s = None;
        while t0.elapsed().as_secs() < 15 {
            let _ = std::process::Command::new(&adb)
                .args(["connect", "127.0.0.1:5558"])
                .output();
            let ok = std::process::Command::new(&adb)
                .args(["-s", "127.0.0.1:5558", "shell", "echo", "ok"])
                .output()
                .ok()
                .is_some_and(|o| String::from_utf8_lossy(&o.stdout).trim() == "ok");
            if ok {
                adb_s = Some(t0.elapsed().as_secs_f64());
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
        let _ = child.kill();
        let out = child.wait_with_output().unwrap();
        let stderr = String::from_utf8_lossy(&out.stderr);
        let pre_ms = parse_restore_total_ms(&stderr).unwrap_or(0.0);
        let adb_ready = adb_s.unwrap_or_else(|| {
            panic!("cycle {cycle} did not reach ADB within 15s; stderr={stderr}")
        });
        pre_ms_all.push(pre_ms);
        adb_s_all.push(adb_ready);
    }

    pre_ms_all.sort_by(f64::total_cmp);
    adb_s_all.sort_by(f64::total_cmp);
    eprintln!(
        "hvf_android_20_restore_cycles: first_frame min={:.1}ms median={:.1}ms max={:.1}ms | adb min={:.3}s median={:.3}s max={:.3}s",
        pre_ms_all[0],
        pre_ms_all[10],
        pre_ms_all[19],
        adb_s_all[0],
        adb_s_all[10],
        adb_s_all[19],
    );
    let _ = std::fs::remove_dir_all(&tmp_root);
}

#[test]
fn hvf_bliss_virgl_20_restore_cycles() {
    let _guard = VM_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let root = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()
        .unwrap();
    let modern = root.join("target/android-modern");
    let kernel = modern.join("kernel");
    let initrd = modern.join("initrd.img");
    let iso = modern.join("Bliss-v16.9.7-x86_64-OFFICIAL-foss-20241011.iso");
    let data = modern.join("data.img");
    if !kernel.exists() || !initrd.exists() || !iso.exists() || !data.exists() {
        eprintln!(
            "SKIP hvf_bliss_virgl_20_restore_cycles: BlissOS 16.9.7 assets missing under {}",
            modern.display()
        );
        return;
    }
    let Some(adb) = find_adb_for_test() else {
        eprintln!("SKIP hvf_bliss_virgl_20_restore_cycles: adb not found");
        return;
    };
    let amulator = root.join("target/release/amulator");
    assert!(
        amulator.exists(),
        "missing {}, run scripts/run-hvf-tests.sh",
        amulator.display()
    );

    let tmp_root =
        std::env::temp_dir().join(format!("amulator-bliss-20cyc-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp_root);
    std::fs::create_dir_all(&tmp_root).unwrap();
    let snap_dir = tmp_root.join("snap");
    let boot_sock = tmp_root.join("boot.sock");
    let iso_ro = format!("{}:ro", iso.display());
    let cmdline = "console=ttyS0 earlyprintk=serial,ttyS0 nokaslr root=/dev/ram0 SRC=/ DATA=/dev/vdb HWC=drm_minigbm GRALLOC=minigbm_arcvm video=1080x1920 SETUPWIZARD=0 NO_SUSPEND=1";

    let mut boot = std::process::Command::new(&amulator)
        .args([
            "boot",
            "--kernel",
            kernel.to_str().unwrap(),
            "--initrd",
            initrd.to_str().unwrap(),
            "--disk",
            &iso_ro,
            "--disk",
            data.to_str().unwrap(),
            "--ram",
            "4G",
            "--cpus",
            "4",
            "--transport",
            "pci",
            "--gpu",
            "virgl",
            "--headless",
            "--forward",
            "tcp:5559-:5555",
            "--control",
            boot_sock.to_str().unwrap(),
            "--cmdline",
            cmdline,
        ])
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("spawn bliss boot");

    let _ = std::process::Command::new(&adb)
        .args(["disconnect", "127.0.0.1:5559"])
        .output();
    let boot_t0 = std::time::Instant::now();
    let mut booted = false;
    while boot_t0.elapsed().as_secs() < 90 {
        let _ = std::process::Command::new(&adb)
            .args(["connect", "127.0.0.1:5559"])
            .output();
        if let Ok(o) = std::process::Command::new(&adb)
            .args([
                "-s",
                "127.0.0.1:5559",
                "shell",
                "getprop",
                "sys.boot_completed",
            ])
            .output()
        {
            if String::from_utf8_lossy(&o.stdout).trim() == "1" {
                booted = true;
                break;
            }
        }
        std::thread::sleep(std::time::Duration::from_secs(1));
    }
    assert!(booted, "BlissOS did not reach sys.boot_completed=1 in 90s");

    let save_out = std::process::Command::new(&amulator)
        .args([
            "snapshot",
            "save",
            "--no-drop-caches",
            "--control",
            boot_sock.to_str().unwrap(),
            snap_dir.to_str().unwrap(),
        ])
        .output()
        .expect("run snapshot save");
    assert!(
        save_out.status.success(),
        "bliss snapshot save failed: {}",
        String::from_utf8_lossy(&save_out.stderr)
    );
    let _ = boot.kill();
    let _ = boot.wait();

    let mut adb_s_all = Vec::with_capacity(20);
    for cycle in 1..=20 {
        let _ = std::process::Command::new(&adb)
            .args(["disconnect", "127.0.0.1:5559"])
            .output();
        let t0 = std::time::Instant::now();
        let mut child = std::process::Command::new(&amulator)
            .args([
                "boot",
                "--kernel",
                kernel.to_str().unwrap(),
                "--initrd",
                initrd.to_str().unwrap(),
                "--disk",
                &iso_ro,
                "--disk",
                data.to_str().unwrap(),
                "--ram",
                "4G",
                "--cpus",
                "4",
                "--transport",
                "pci",
                "--gpu",
                "virgl",
                "--headless",
                "--restore",
                snap_dir.to_str().unwrap(),
                "--forward",
                "tcp:5559-:5555",
                "--cmdline",
                cmdline,
            ])
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .expect("spawn bliss --restore");

        let mut adb_s = None;
        while t0.elapsed().as_secs() < 15 {
            let _ = std::process::Command::new(&adb)
                .args(["connect", "127.0.0.1:5559"])
                .output();
            let ok = std::process::Command::new(&adb)
                .args(["-s", "127.0.0.1:5559", "shell", "echo", "ok"])
                .output()
                .ok()
                .is_some_and(|o| String::from_utf8_lossy(&o.stdout).trim() == "ok");
            if ok {
                adb_s = Some(t0.elapsed().as_secs_f64());
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
        let _ = child.kill();
        let out = child.wait_with_output().unwrap();
        let stderr = String::from_utf8_lossy(&out.stderr);
        let adb_ready = adb_s.unwrap_or_else(|| {
            panic!("bliss cycle {cycle} did not reach ADB within 15s; stderr={stderr}")
        });
        adb_s_all.push(adb_ready);
    }

    adb_s_all.sort_by(f64::total_cmp);
    eprintln!(
        "hvf_bliss_virgl_20_restore_cycles: adb min={:.3}s median={:.3}s max={:.3}s",
        adb_s_all[0], adb_s_all[10], adb_s_all[19],
    );
    let _ = std::fs::remove_dir_all(&tmp_root);
}

fn process_cpu_secs() -> f64 {
    let mut usage = std::mem::MaybeUninit::<libc::rusage>::zeroed();
    // SAFETY: `usage` is a valid out-pointer for `getrusage(RUSAGE_SELF, ...)`.
    let rc = unsafe { libc::getrusage(libc::RUSAGE_SELF, usage.as_mut_ptr()) };
    assert_eq!(rc, 0, "getrusage failed");
    // SAFETY: `getrusage` succeeded and initialized `usage`.
    let u = unsafe { usage.assume_init() };
    let user = u.ru_utime.tv_sec as f64 + f64::from(u.ru_utime.tv_usec) / 1_000_000.0;
    let sys = u.ru_stime.tv_sec as f64 + f64::from(u.ru_stime.tv_usec) / 1_000_000.0;
    user + sys
}

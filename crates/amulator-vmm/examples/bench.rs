use std::io::Write;
use std::sync::{Arc, Mutex};
use std::time::Instant;

use amulator_hv::{HvError, HvfHypervisor, Hypervisor, MemPerm, Reg, Vcpu, Vm, VmExit};
use amulator_vmm::{boot_linux, boot_linux_with_config, BootConfig, DiskConfig, GuestMemory};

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
    let entry_off = payload_off;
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
            VmExit::IrqWindow | VmExit::EptViolation { .. } => {}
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

    // 3. Boot-to-first-byte + boot-to-shell + virtio-blk disk read/write MB/s
    let alpine_dir = std::path::Path::new("target/alpine");
    let alpine_kernel = alpine_dir.join("vmlinuz-virt");
    let alpine_ext4 = alpine_dir.join("initramfs-ext4");
    let alpine_disk = alpine_dir.join("disk.img");

    if alpine_kernel.exists() && alpine_ext4.exists() && alpine_disk.exists() {
        bench_disk_and_shell(
            std::fs::read(alpine_kernel).expect("read vmlinuz-virt"),
            std::fs::read(alpine_ext4).expect("read initramfs-ext4"),
            alpine_disk,
        );
    } else {
        let kernel = synthetic_bzimage();
        let first_byte_ns = Arc::new(Mutex::new(None));
        let tracker = FirstByteTracker {
            start: Instant::now(),
            first_byte_ns: first_byte_ns.clone(),
        };
        let hv2 = HvfHypervisor::new();
        let _ = boot_linux(
            &hv2,
            &kernel,
            None,
            "console=ttyS0 earlyprintk=serial,ttyS0 nokaslr",
            Box::new(tracker),
            None,
        );
        if let Some(ns) = *first_byte_ns.lock().unwrap() {
            println!(
                "synthetic bzImage boot to first serial byte: {:.2} ms",
                (ns as f64) / 1e6
            );
        };
    }
    std::process::exit(0);
}

struct CaptureWriter {
    buf: Arc<Mutex<Vec<u8>>>,
    start: Instant,
    first_byte_ns: Arc<Mutex<Option<u128>>>,
}
impl Write for CaptureWriter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        {
            let mut fb = self.first_byte_ns.lock().unwrap();
            if fb.is_none() && !buf.is_empty() {
                *fb = Some(self.start.elapsed().as_nanos());
            }
        }
        self.buf.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn bench_disk_and_shell(kernel: Vec<u8>, initrd: Vec<u8>, disk_src: std::path::PathBuf) {
    let tmp_disk = std::env::temp_dir().join(format!("amulator_bench_{}.img", std::process::id()));
    std::fs::copy(&disk_src, &tmp_disk).expect("copy disk.img");

    let out = Arc::new(Mutex::new(Vec::new()));
    let first_byte_ns = Arc::new(Mutex::new(None));
    let (tx, rx) = std::sync::mpsc::channel::<Vec<u8>>();
    let config = BootConfig {
        ram_size: 512 * 1024 * 1024,
        disks: vec![DiskConfig {
            path: tmp_disk.clone(),
            read_only: false,
        }],
        ..Default::default()
    };

    let boot_start = Instant::now();
    let writer = CaptureWriter {
        buf: out.clone(),
        start: boot_start,
        first_byte_ns: first_byte_ns.clone(),
    };
    let handle = std::thread::spawn(move || {
        let hv = HvfHypervisor::new();
        boot_linux_with_config(
            &hv,
            &kernel,
            Some(&initrd),
            "console=ttyS0 earlyprintk=serial,ttyS0 nokaslr root=/dev/vda rootfstype=ext4 rw modules=ext4",
            &config,
            Box::new(writer),
            Some(&rx),
        )
    });

    let mut shell_ms = None;
    while boot_start.elapsed() < std::time::Duration::from_secs(20) {
        let text = String::from_utf8_lossy(&out.lock().unwrap()).into_owned();
        if text.contains("Mounting root: ok.") && text.contains("~ #") {
            shell_ms = Some(boot_start.elapsed().as_secs_f64() * 1000.0);
            break;
        }
        if handle.is_finished() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }

    if let Some(ms) = shell_ms {
        if let Some(ns) = *first_byte_ns.lock().unwrap() {
            println!(
                "Alpine boot to first serial byte: {:.2} ms",
                (ns as f64) / 1e6
            );
        }
        println!("Alpine boot to ext4 shell: {ms:.1} ms");

        // Write 64 MiB
        let write_start = Instant::now();
        let _ = tx.send(
            b"\nmount -o remount,rw / && dd if=/dev/zero of=/root/bench.bin bs=1M count=64 && sync && printf 'W_' && echo 'DONE'\n"
                .to_vec(),
        );
        while write_start.elapsed() < std::time::Duration::from_secs(30) {
            if String::from_utf8_lossy(&out.lock().unwrap()).contains("W_DONE") {
                let mb_s = 64.0 / write_start.elapsed().as_secs_f64();
                println!("virtio-blk 64 MiB write: {mb_s:.1} MB/s");
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }

        // Read 64 MiB (after dropping page cache)
        let read_start = Instant::now();
        let _ = tx.send(
            b"\necho 3 > /proc/sys/vm/drop_caches && dd if=/root/bench.bin of=/dev/null bs=1M && printf 'R_' && echo 'DONE'\n"
                .to_vec(),
        );
        while read_start.elapsed() < std::time::Duration::from_secs(30) {
            if String::from_utf8_lossy(&out.lock().unwrap()).contains("R_DONE") {
                let mb_s = 64.0 / read_start.elapsed().as_secs_f64();
                println!("virtio-blk 64 MiB read:  {mb_s:.1} MB/s");
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }

        // Idle CPU % over 2s at shell prompt
        let cpu0 = process_cpu_secs();
        let wall0 = Instant::now();
        std::thread::sleep(std::time::Duration::from_secs(2));
        let cpu_pct = ((process_cpu_secs() - cpu0) / wall0.elapsed().as_secs_f64()) * 100.0;
        println!("Idle CPU usage (kqueue HLT): {cpu_pct:.2}%");

        // wget throughput (4 MiB from host HTTP server via libslirp 10.0.2.2)
        if let Ok(listener) = std::net::TcpListener::bind("127.0.0.1:0") {
            let port = listener.local_addr().unwrap().port();
            std::thread::spawn(move || {
                if let Ok((mut stream, _)) = listener.accept() {
                    let mut req = [0u8; 512];
                    let _ = std::io::Read::read(&mut stream, &mut req);
                    let hdr = format!(
                        "HTTP/1.0 200 OK\r\nContent-Length: {}\r\n\r\n",
                        4 * 1024 * 1024
                    );
                    let _ = stream.write_all(hdr.as_bytes());
                    let chunk = vec![b'A'; 64 * 1024];
                    for _ in 0..64 {
                        if stream.write_all(&chunk).is_err() {
                            break;
                        }
                    }
                }
            });
            let cmd = format!(
                "\nmodprobe af_packet && ip link set eth0 up && udhcpc -i eth0 -n -q >/dev/null 2>&1 && wget -q -O /dev/null http://10.0.2.2:{port}/ && printf 'NET_' && echo 'DONE'\n"
            );
            let net_start = Instant::now();
            let _ = tx.send(cmd.into_bytes());
            while net_start.elapsed() < std::time::Duration::from_secs(30) {
                if String::from_utf8_lossy(&out.lock().unwrap()).contains("NET_DONE") {
                    let mb_s = 4.0 / net_start.elapsed().as_secs_f64();
                    println!("virtio-net wget 4 MiB: {mb_s:.2} MB/s");
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
        }
    }

    let _ = tx.send(b"\npoweroff -f\n".to_vec());
    let _ = handle.join();
    let _ = std::fs::remove_file(&tmp_disk);
}

fn process_cpu_secs() -> f64 {
    let mut ru = std::mem::MaybeUninit::<libc::rusage>::uninit();
    // SAFETY: `ru` is a valid stack buffer for `getrusage(RUSAGE_SELF)`.
    if unsafe { libc::getrusage(libc::RUSAGE_SELF, ru.as_mut_ptr()) } == 0 {
        // SAFETY: `getrusage` succeeded and initialized `ru`.
        let ru = unsafe { ru.assume_init() };
        let u = ru.ru_utime.tv_sec as f64 + (ru.ru_utime.tv_usec as f64) / 1e6;
        let s = ru.ru_stime.tv_sec as f64 + (ru.ru_stime.tv_usec as f64) / 1e6;
        u + s
    } else {
        0.0
    }
}

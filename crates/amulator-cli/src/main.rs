use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};

use amulator_display::{
    run_window_loop, DisplayInputEvent, DisplaySink, HeadlessDisplay, WindowDisplaySink,
};
use amulator_hv::{HvfHypervisor, Hypervisor};
use amulator_net::PortForward;
use amulator_vmm::{
    boot_linux_with_display, run_hello_guest, BootConfig, DiskConfig, GpuMode, GuestMode,
    StopReason, TransportKind,
};
use anyhow::{bail, Context, Result};
use clap::{Parser, Subcommand, ValueEnum};
use tracing_subscriber::EnvFilter;

#[derive(Parser)]
#[command(name = "amulator", about = "Lightweight Android emulator (HVF)")]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(clap::Args)]
struct BootArgs {
    /// Path to Linux x86_64 bzImage (required unless --restore is set).
    #[arg(long)]
    kernel: Option<PathBuf>,
    /// Optional path to initrd / initramfs image.
    #[arg(long)]
    initrd: Option<PathBuf>,
    /// Raw disk image(s) for virtio-blk (/dev/vda, /dev/vdb, ...). Append `:ro` for read-only.
    #[arg(long = "disk")]
    disks: Vec<String>,
    /// Attach first disk read-only.
    #[arg(long)]
    ro: bool,
    /// Guest RAM size (e.g. 256M, 512M, 1G).
    #[arg(long, default_value = "256M")]
    ram: String,
    /// Host-to-guest port forward (e.g. tcp:5555-:5555).
    #[arg(long = "forward")]
    forwards: Vec<String>,
    /// VirtIO transport (mmio or pci).
    #[arg(long, value_enum, default_value_t = TransportArg::Mmio)]
    transport: TransportArg,
    /// Number of vCPUs (defaults to 4 when host has >= 4 cores, else 2).
    #[arg(long)]
    cpus: Option<u8>,
    /// Virtual display resolution (WxH).
    #[arg(long, default_value = "1080x1920")]
    display: String,
    /// GPU rendering mode (virgl 3D or software 2D; defaults to virgl on boot, software on --restore).
    #[arg(long, value_enum)]
    gpu: Option<GpuArg>,
    /// Write virtio-gpu command/fence/virglrenderer trace to a file.
    #[arg(long)]
    gpu_trace: Option<PathBuf>,
    /// Show live FPS and presented frame counts in the emulator window title.
    #[arg(long)]
    gpu_debug_overlay: bool,
    /// Run without opening a GUI window (HeadlessDisplay sink).
    #[arg(long)]
    headless: bool,
    /// Print per-vCPU VM exit rates every 5 seconds.
    #[arg(long)]
    stats: bool,
    /// Wait for the guest shell prompt, run commands, power off, and exit.
    #[arg(long)]
    exec: Option<String>,
    /// Read commands from a script file, run at the guest shell prompt, power off, and exit.
    #[arg(long)]
    script: Option<PathBuf>,
    /// Kernel command line.
    #[arg(long, default_value = "console=ttyS0 earlyprintk=serial,ttyS0")]
    cmdline: String,
    /// Unix domain socket path for live VMM control (save, pause, resume, quit, status).
    #[arg(long)]
    control: Option<PathBuf>,
    /// Restore VM state from a saved snapshot name or directory.
    #[arg(long)]
    restore: Option<PathBuf>,
}

#[derive(Subcommand)]
enum Commands {
    /// Check host macOS version, CPU, HVF support, and entitlement.
    Doctor,
    /// Run the tiny x86 hello-world guest on HVF.
    RunTest {
        /// Guest CPU mode to test.
        #[arg(long, value_enum, default_value_t = ModeArg::Both)]
        mode: ModeArg,
    },
    /// Boot an x86_64 Linux bzImage kernel to a serial console.
    Boot(Box<BootArgs>),
    /// Manage live VM snapshots via a control socket.
    Snapshot {
        #[command(subcommand)]
        action: SnapshotAction,
    },
}

#[derive(Subcommand)]
enum SnapshotAction {
    /// Save a live VM snapshot via the control socket.
    Save {
        /// Snapshot name (under ~/.amulator/snapshots/) or directory path.
        name: String,
        /// Control socket path passed to `amulator boot --control`.
        #[arg(long, default_value = "/tmp/amulator.sock")]
        control: PathBuf,
        /// Compress guest RAM with zstd (smaller file, slower restore).
        #[arg(long)]
        zstd: bool,
        /// Skip asking the guest to drop page caches (`sync && echo 3 > /proc/sys/vm/drop_caches`) before saving.
        #[arg(long)]
        no_drop_caches: bool,
    },
}

#[derive(Clone, Copy, ValueEnum)]
enum ModeArg {
    Real,
    Long,
    Both,
}

#[derive(Clone, Copy, ValueEnum)]
enum TransportArg {
    Mmio,
    Pci,
}

#[derive(Clone, Copy, ValueEnum)]
enum GpuArg {
    Software,
    Virgl,
    VirglCgl,
}

fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(EnvFilter::from_default_env())
        .init();

    let cli = Cli::parse();
    match cli.command {
        Commands::Doctor => run_doctor(),
        Commands::RunTest { mode } => run_test(mode),
        Commands::Boot(args) => run_boot(*args),
        Commands::Snapshot { action } => run_snapshot(action),
    }
}

fn resolve_snapshot_dir(name: &Path) -> PathBuf {
    let s = name.to_string_lossy();
    if s.contains('/') || s.starts_with('.') {
        name.to_path_buf()
    } else if let Some(home) = std::env::var_os("HOME") {
        PathBuf::from(home).join(".amulator/snapshots").join(name)
    } else {
        name.to_path_buf()
    }
}

fn find_adb_binary() -> Option<PathBuf> {
    if let Some(home) = std::env::var_os("HOME") {
        let sdk = PathBuf::from(home).join("Library/Android/sdk/platform-tools/adb");
        if sdk.exists() {
            return Some(sdk);
        }
    }
    Command::new("adb")
        .arg("version")
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|_| PathBuf::from("adb"))
}

fn drop_guest_caches() {
    let Some(adb) = find_adb_binary() else {
        return;
    };
    let _ = Command::new(&adb)
        .args(["connect", "127.0.0.1:5555"])
        .output();
    let _ = Command::new(&adb)
        .args([
            "-s",
            "127.0.0.1:5555",
            "shell",
            "sync && echo 3 > /proc/sys/vm/drop_caches",
        ])
        .output();
}

fn run_snapshot(action: SnapshotAction) -> Result<()> {
    use std::io::{BufRead, BufReader};
    use std::os::unix::net::UnixStream;
    match action {
        SnapshotAction::Save {
            name,
            control,
            zstd,
            no_drop_caches,
        } => {
            if !no_drop_caches {
                drop_guest_caches();
            }
            let dir = resolve_snapshot_dir(Path::new(&name));
            let mut stream = UnixStream::connect(&control).with_context(|| {
                format!("failed to connect to control socket {}", control.display())
            })?;
            let cmd = if zstd {
                format!("save --zstd {}\n", dir.display())
            } else {
                format!("save {}\n", dir.display())
            };
            stream.write_all(cmd.as_bytes())?;
            let mut reply = String::new();
            BufReader::new(stream).read_line(&mut reply)?;
            let reply = reply.trim();
            if let Some(err) = reply.strip_prefix("ERR ") {
                bail!("snapshot save failed: {err}");
            }
            println!("{reply}");
            Ok(())
        }
    }
}

fn run_doctor() -> Result<()> {
    let os_ver = sysctl_str(c"kern.osproductversion").unwrap_or_else(|| "unknown".into());
    let cpu_brand = sysctl_str(c"machdep.cpu.brand_string")
        .or_else(|| sysctl_str(c"hw.machine"))
        .unwrap_or_else(|| "unknown".into());
    let arch = std::env::consts::ARCH;

    let hv = HvfHypervisor::new();
    let hv_supported = hv.is_supported();
    let has_entitlement = check_hypervisor_entitlement();

    println!("Amulator Doctor");
    println!("---------------");
    println!("[PASS] macOS version : {os_ver}");
    println!("[PASS] CPU           : {cpu_brand} ({arch})");
    println!(
        "[{}] kern.hv_support: {}",
        if hv_supported { "PASS" } else { "FAIL" },
        if hv_supported {
            "1 (supported)"
        } else {
            "0 or unavailable"
        }
    );
    println!(
        "[{}] entitlement   : com.apple.security.hypervisor {}",
        if has_entitlement { "PASS" } else { "FAIL" },
        if has_entitlement {
            "present"
        } else {
            "missing (run ./scripts/codesign.sh <binary>)"
        }
    );

    if !hv_supported || !has_entitlement {
        bail!("doctor checks failed");
    }
    Ok(())
}

fn run_test(mode: ModeArg) -> Result<()> {
    let hv = HvfHypervisor::new();
    if !hv.is_supported() {
        bail!("Hypervisor.framework is not supported on this host (kern.hv_support != 1)");
    }

    let modes = match mode {
        ModeArg::Real => vec![("16-bit real mode", GuestMode::RealMode)],
        ModeArg::Long => vec![("64-bit long mode", GuestMode::LongMode)],
        ModeArg::Both => vec![
            ("16-bit real mode", GuestMode::RealMode),
            ("64-bit long mode", GuestMode::LongMode),
        ],
    };

    for (label, guest_mode) in modes {
        println!("Running guest ({label})...");
        let mut stdout = io::stdout().lock();
        let stats = run_hello_guest(&hv, guest_mode, &mut stdout)
            .with_context(|| format!("failed to run {label} guest"))?;
        if stats.stop_reason != StopReason::Halted {
            bail!("guest stopped unexpectedly: {:?}", stats.stop_reason);
        }
        println!("Guest halted cleanly after {} VM exits.", stats.exits);
    }
    Ok(())
}

fn parse_ram_size(spec: &str) -> Result<usize> {
    let s = spec.trim();
    let (num, mult) = if let Some(n) = s.strip_suffix(['G', 'g']) {
        (n, 1024 * 1024 * 1024)
    } else if let Some(n) = s.strip_suffix(['M', 'm']) {
        (n, 1024 * 1024)
    } else if let Some(n) = s.strip_suffix(['K', 'k']) {
        (n, 1024)
    } else {
        (s, 1)
    };
    let val: usize = num
        .parse()
        .with_context(|| format!("invalid RAM size '{spec}'"))?;
    val.checked_mul(mult).context("RAM size overflows usize")
}

fn parse_display_size(spec: &str) -> Result<(u32, u32)> {
    let (w_str, h_str) = spec
        .split_once(['x', 'X'])
        .with_context(|| format!("invalid display size '{spec}' (expected WxH)"))?;
    let w: u32 = w_str
        .parse()
        .with_context(|| format!("invalid display width '{w_str}'"))?;
    let h: u32 = h_str
        .parse()
        .with_context(|| format!("invalid display height '{h_str}'"))?;
    if w == 0 || h == 0 || w > 4096 || h > 4096 {
        bail!("display dimensions must be in 1..=4096");
    }
    Ok((w, h))
}

fn run_boot(args: BootArgs) -> Result<()> {
    let hv = HvfHypervisor::new();
    if !hv.is_supported() {
        bail!("Hypervisor.framework is not supported on this host (kern.hv_support != 1)");
    }

    let ram_size = parse_ram_size(&args.ram)?;
    let net_forwards = args
        .forwards
        .iter()
        .map(|s| PortForward::parse(s).map_err(anyhow::Error::from))
        .collect::<Result<Vec<_>>>()?;
    let restore_from = args.restore.as_deref().map(resolve_snapshot_dir);
    let kernel = match args.kernel {
        Some(ref k) => {
            std::fs::read(k).with_context(|| format!("failed to read kernel {}", k.display()))?
        }
        None if restore_from.is_some() => Vec::new(),
        None => bail!("--kernel is required unless --restore is specified"),
    };
    let initrd = match args.initrd {
        Some(ref p) => Some(
            std::fs::read(p).with_context(|| format!("failed to read initrd {}", p.display()))?,
        ),
        None => None,
    };
    let disks = args
        .disks
        .iter()
        .enumerate()
        .map(|(i, spec)| {
            let (path_str, ro_suffix) = match spec.strip_suffix(":ro") {
                Some(p) => (p, true),
                None => (spec.as_str(), false),
            };
            DiskConfig {
                path: PathBuf::from(path_str),
                read_only: ro_suffix || (i == 0 && args.ro),
            }
        })
        .collect();
    let transport = match args.transport {
        TransportArg::Mmio => TransportKind::Mmio,
        TransportArg::Pci => TransportKind::Pci,
    };
    let (display_width, display_height) = parse_display_size(&args.display)?;
    let gpu_mode = match args.gpu {
        Some(GpuArg::Software) => GpuMode::Software,
        Some(GpuArg::Virgl) => GpuMode::Virgl,
        Some(GpuArg::VirglCgl) => GpuMode::VirglCgl,
        None if restore_from.is_some() => GpuMode::Software,
        None => GpuMode::Virgl,
    };
    let cpus = args
        .cpus
        .unwrap_or_else(|| {
            if std::thread::available_parallelism()
                .map(|n| n.get())
                .unwrap_or(2)
                >= 4
            {
                4
            } else {
                2
            }
        })
        .max(1);
    let config = BootConfig {
        ram_size,
        disks,
        net_forwards,
        transport,
        cpus,
        display_width,
        display_height,
        gpu_mode,
        gpu_trace: args.gpu_trace.clone(),
        print_stats: args.stats,
        control_socket: args.control.clone(),
        restore_from,
    };

    let exec_script = if let Some(ref p) = args.script {
        Some(
            std::fs::read_to_string(p)
                .with_context(|| format!("failed to read script {}", p.display()))?,
        )
    } else {
        args.exec.clone()
    };

    let (tx, rx) = mpsc::channel::<Vec<u8>>();
    if exec_script.is_none() {
        let stdin_tx = tx.clone();
        std::thread::spawn(move || {
            let mut stdin = io::stdin().lock();
            let mut buf = [0u8; 64];
            while let Ok(n) = stdin.read(&mut buf) {
                if n == 0 {
                    break;
                }
                if stdin_tx.send(buf[..n].to_vec()).is_err() {
                    break;
                }
            }
        });
    }

    let _tty_guard = if exec_script.is_none() {
        Some(RawTerminalGuard::enter())
    } else {
        None
    };

    let console_out = Box::new(ConsoleObserver::new(tx.clone(), exec_script.clone()));

    if args.headless || exec_script.is_some() {
        let sink = Arc::new(HeadlessDisplay::new());
        let stats = boot_linux_with_display(
            &hv,
            &kernel,
            initrd.as_deref(),
            &args.cmdline,
            &config,
            console_out,
            Some(&rx),
            Some(sink.clone()),
            None,
        )?;
        let (w, h) = sink.last_size();
        println!(
            "\nVM stopped ({:?}) after {} exits ({} frames, {}x{}).",
            stats.stop_reason,
            stats.exits,
            sink.frame_count(),
            w,
            h
        );
        return Ok(());
    }

    let sink = WindowDisplaySink::new(display_width, display_height);
    sink.set_debug_overlay(args.gpu_debug_overlay);
    let (input_tx, input_rx) = mpsc::channel::<DisplayInputEvent>();
    let vmm_sink = sink.clone();
    let vmm_cmdline = args.cmdline;
    let vmm_handle = std::thread::Builder::new()
        .name("amulator-vmm".to_string())
        .spawn(move || {
            let hv = HvfHypervisor::new();
            let res = boot_linux_with_display(
                &hv,
                &kernel,
                initrd.as_deref(),
                &vmm_cmdline,
                &config,
                console_out,
                Some(&rx),
                Some(vmm_sink.clone()),
                Some(input_rx),
            );
            vmm_sink.request_quit();
            res
        })?;

    run_window_loop(
        "Amulator",
        display_width,
        display_height,
        sink.clone(),
        move |ev| {
            let _ = input_tx.send(ev);
        },
    )
    .map_err(|e| anyhow::anyhow!("display window error: {e}"))?;

    if let Ok(Ok(stats)) = vmm_handle.join() {
        println!(
            "\nVM stopped ({:?}) after {} exits (frames={}, iosurface={}, xrgb={}).",
            stats.stop_reason,
            stats.exits,
            sink.frame_count(),
            sink.iosurface_frame_count(),
            sink.xrgb_frame_count()
        );
    }
    Ok(())
}

fn sysctl_str(name: &std::ffi::CStr) -> Option<String> {
    amulator_hv::hvf::sysctl_string(name)
}

fn check_hypervisor_entitlement() -> bool {
    let Ok(exe) = std::env::current_exe() else {
        return false;
    };
    let Ok(output) = Command::new("codesign")
        .args(["-d", "--entitlements", ":-"])
        .arg(&exe)
        .output()
    else {
        return false;
    };
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    stdout.contains("com.apple.security.hypervisor")
        || stderr.contains("com.apple.security.hypervisor")
}

static HAS_ORIG_TERMIOS: AtomicBool = AtomicBool::new(false);
static mut ORIG_TERMIOS: std::mem::MaybeUninit<libc::termios> = std::mem::MaybeUninit::uninit();

extern "C" fn restore_tty_on_signal(_sig: libc::c_int) {
    if HAS_ORIG_TERMIOS.load(Ordering::Acquire) {
        // SAFETY: `ORIG_TERMIOS` was initialized before `HAS_ORIG_TERMIOS` was set to `true`,
        // and `tcsetattr` is async-signal-safe per POSIX.
        unsafe {
            libc::tcsetattr(
                libc::STDIN_FILENO,
                libc::TCSANOW,
                (*std::ptr::addr_of!(ORIG_TERMIOS)).as_ptr(),
            );
            libc::signal(libc::SIGINT, libc::SIG_DFL);
            libc::raise(libc::SIGINT);
        }
    }
}

struct RawTerminalGuard {
    active: bool,
}

impl RawTerminalGuard {
    fn enter() -> Self {
        // SAFETY: `isatty` and `tcgetattr`/`tcsetattr` operate on standard input fd 0.
        unsafe {
            if libc::isatty(libc::STDIN_FILENO) != 1 {
                return Self { active: false };
            }
            let mut orig = std::mem::MaybeUninit::<libc::termios>::uninit();
            if libc::tcgetattr(libc::STDIN_FILENO, orig.as_mut_ptr()) != 0 {
                return Self { active: false };
            }
            let orig_val = orig.assume_init();
            std::ptr::addr_of_mut!(ORIG_TERMIOS).write(std::mem::MaybeUninit::new(orig_val));
            HAS_ORIG_TERMIOS.store(true, Ordering::Release);

            let mut raw = orig_val;
            libc::cfmakeraw(&mut raw);
            // Keep OPOST so `\n` still translates cleanly on output if needed, or leave raw?
            // Actually cfmakeraw disables OPOST; re-enable OPOST so host println! stays aligned.
            raw.c_oflag |= libc::OPOST;
            if libc::tcsetattr(libc::STDIN_FILENO, libc::TCSANOW, &raw) != 0 {
                HAS_ORIG_TERMIOS.store(false, Ordering::Release);
                return Self { active: false };
            }
            libc::signal(
                libc::SIGINT,
                restore_tty_on_signal as *const () as libc::sighandler_t,
            );
            Self { active: true }
        }
    }
}

impl Drop for RawTerminalGuard {
    fn drop(&mut self) {
        if self.active && HAS_ORIG_TERMIOS.swap(false, Ordering::AcqRel) {
            // SAFETY: `ORIG_TERMIOS` was initialized in `enter()`.
            unsafe {
                libc::tcsetattr(
                    libc::STDIN_FILENO,
                    libc::TCSANOW,
                    (*std::ptr::addr_of!(ORIG_TERMIOS)).as_ptr(),
                );
                libc::signal(libc::SIGINT, libc::SIG_DFL);
            }
        }
    }
}

struct ConsoleObserver {
    tail: String,
    hinted: bool,
    exec_script: Option<String>,
    exec_sent: bool,
    tx: mpsc::Sender<Vec<u8>>,
}

impl ConsoleObserver {
    fn new(tx: mpsc::Sender<Vec<u8>>, exec_script: Option<String>) -> Self {
        Self {
            tail: String::new(),
            hinted: false,
            exec_script,
            exec_sent: false,
            tx,
        }
    }
}

impl io::Write for ConsoleObserver {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let mut out = io::stdout().lock();
        out.write_all(buf)?;
        out.flush()?;

        self.tail.push_str(&String::from_utf8_lossy(buf));
        if self.tail.len() > 2048 {
            let cut = self.tail.len() - 1024;
            let start = self
                .tail
                .char_indices()
                .find(|(i, _)| *i >= cut)
                .map_or(self.tail.len(), |(i, _)| i);
            self.tail.drain(..start);
        }

        if !self.hinted
            && (self.tail.contains("Mounting root: failed")
                || self.tail.contains("Mounting boot media: failed"))
        {
            self.hinted = true;
            eprintln!(
                "\n[amulator hint] Guest failed to mount root; for ext4 disks use --initrd target/alpine/initramfs-ext4"
            );
        }

        if !self.exec_sent && (self.tail.ends_with("~ # ") || self.tail.ends_with("/ # ")) {
            if let Some(script) = self.exec_script.take() {
                self.exec_sent = true;
                let payload = format!("{script}\npoweroff -f\n");
                let _ = self.tx.send(payload.into_bytes());
            }
        }

        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        io::stdout().lock().flush()
    }
}

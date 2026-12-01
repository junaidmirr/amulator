use std::io::{self, Read};
use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;

use amulator_hv::{HvfHypervisor, Hypervisor};
use amulator_net::PortForward;
use amulator_vmm::{
    boot_linux_with_config, run_hello_guest, BootConfig, DiskConfig, GuestMode, StopReason,
    TransportKind,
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
    /// Path to Linux x86_64 bzImage.
    #[arg(long)]
    kernel: PathBuf,
    /// Optional path to initrd / initramfs image.
    #[arg(long)]
    initrd: Option<PathBuf>,
    /// Optional raw disk image for virtio-blk (/dev/vda).
    #[arg(long)]
    disk: Option<PathBuf>,
    /// Attach disk read-only.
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
    /// Number of vCPUs.
    #[arg(long, default_value_t = 1)]
    cpus: u8,
    /// Kernel command line.
    #[arg(long, default_value = "console=ttyS0 earlyprintk=serial,ttyS0")]
    cmdline: String,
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
    Boot(BootArgs),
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

fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(EnvFilter::from_default_env())
        .init();

    let cli = Cli::parse();
    match cli.command {
        Commands::Doctor => run_doctor(),
        Commands::RunTest { mode } => run_test(mode),
        Commands::Boot(args) => run_boot(args),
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
    let kernel = std::fs::read(&args.kernel)
        .with_context(|| format!("failed to read kernel {}", args.kernel.display()))?;
    let initrd = match args.initrd {
        Some(ref p) => Some(
            std::fs::read(p).with_context(|| format!("failed to read initrd {}", p.display()))?,
        ),
        None => None,
    };
    let disk = args.disk.map(|path| DiskConfig {
        path,
        read_only: args.ro,
    });
    let transport = match args.transport {
        TransportArg::Mmio => TransportKind::Mmio,
        TransportArg::Pci => TransportKind::Pci,
    };
    let config = BootConfig {
        ram_size,
        disk,
        net_forwards,
        transport,
        cpus: args.cpus.max(1),
    };

    let (tx, rx) = mpsc::channel::<Vec<u8>>();
    std::thread::spawn(move || {
        let mut stdin = io::stdin().lock();
        let mut buf = [0u8; 64];
        while let Ok(n) = stdin.read(&mut buf) {
            if n == 0 {
                break;
            }
            if tx.send(buf[..n].to_vec()).is_err() {
                break;
            }
        }
    });

    let _tty_guard = RawTerminalGuard::enter();

    let stats = boot_linux_with_config(
        &hv,
        &kernel,
        initrd.as_deref(),
        &args.cmdline,
        &config,
        Box::new(io::stdout()),
        Some(&rx),
    )?;
    println!(
        "\nVM stopped ({:?}) after {} exits.",
        stats.stop_reason, stats.exits
    );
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

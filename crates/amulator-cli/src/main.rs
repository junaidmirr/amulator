use std::io;
use std::process::Command;

use amulator_hv::{HvfHypervisor, Hypervisor};
use amulator_vmm::{run_hello_guest, GuestMode, StopReason};
use anyhow::{bail, Context, Result};
use clap::{Parser, Subcommand, ValueEnum};
use tracing_subscriber::EnvFilter;

#[derive(Parser)]
#[command(
    name = "amulator",
    about = "Lightweight Android emulator (Phase 1 HVF bring-up)"
)]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    /// Check host macOS version, CPU, HVF support, and entitlement.
    Doctor,
    /// Run the tiny x86 hello-world guest on HVF.
    RunTest {
        /// Guest CPU mode to test.
        #[arg(long, value_enum, default_value_t = ModeArg::Real)]
        mode: ModeArg,
    },
}

#[derive(Clone, Copy, ValueEnum)]
enum ModeArg {
    Real,
    Long,
    Both,
}

fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(EnvFilter::from_default_env())
        .init();

    let cli = Cli::parse();
    match cli.command {
        Commands::Doctor => run_doctor(),
        Commands::RunTest { mode } => run_test(mode),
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

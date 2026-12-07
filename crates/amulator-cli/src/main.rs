use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};

use amulator_display::{
    run_window_loop_with_settings, DisplayInputEvent, DisplaySink, EmulatorSettings,
    HeadlessDisplay, WindowDisplaySink,
};
use amulator_hv::{HostHypervisor, Hypervisor};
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
    /// Quick mode: use software GPU + snapshot restore/save for sub-2s resume.
    #[arg(long)]
    quick: bool,
    /// Force full SHA-256 verification of base disk images (bypassing the sidecar cache).
    #[arg(long)]
    verify_images: bool,
    /// Enable host microphone capture (prompts for macOS Microphone permission).
    #[arg(long)]
    mic: bool,
    /// Initial window scale factor (e.g. 0.5 or 1.0).
    #[arg(long)]
    scale: Option<f32>,
}

#[derive(clap::Args)]
struct RunArgs {
    /// Force a cold boot instead of restoring the 'default' snapshot.
    #[arg(long)]
    cold: bool,
    /// Quick boot mode: use software GPU and save/restore the 'default' snapshot.
    #[arg(long)]
    quick: bool,
    /// GPU rendering mode (virgl 3D or software 2D; defaults to virgl on cold boot, software with --quick).
    #[arg(long, value_enum)]
    gpu: Option<GpuArg>,
    /// Number of vCPUs (defaults to 4 when host has >= 4 cores, else 2).
    #[arg(long)]
    cpus: Option<u8>,
    /// Guest RAM size (e.g. 2G).
    #[arg(long)]
    ram: Option<String>,
    /// Run without opening a GUI window.
    #[arg(long)]
    headless: bool,
    /// Delete the 'default' snapshot and data.img before starting.
    #[arg(long)]
    reset: bool,
    /// Directory for Android images (defaults to ./target/android or ~/.amulator/android).
    #[arg(long)]
    dir: Option<PathBuf>,
    /// Control socket path (defaults to /tmp/amulator.sock).
    #[arg(long, default_value = "/tmp/amulator.sock")]
    control: PathBuf,
    /// Host-to-guest port forward(s) (defaults to tcp:5555-:5555).
    #[arg(long = "forward")]
    forwards: Vec<String>,
    /// Force full SHA-256 verification of base disk images (bypassing the sidecar cache).
    #[arg(long)]
    verify_images: bool,
    /// Enable host microphone capture (prompts for macOS Microphone permission).
    #[arg(long)]
    mic: bool,
    /// Initial window scale factor (e.g. 0.5 or 1.0).
    #[arg(long)]
    scale: Option<f32>,
    /// Android image to run (android9 or bliss).
    #[arg(long, value_enum, default_value_t = ImageArg::Android9)]
    image: ImageArg,
}

#[derive(Subcommand)]
enum Commands {
    /// Check host macOS version, CPU, HVF support, entitlement, libs, images, and snapshots.
    Doctor,
    /// Run the tiny x86 hello-world guest on HVF.
    RunTest {
        /// Guest CPU mode to test.
        #[arg(long, value_enum, default_value_t = ModeArg::Both)]
        mode: ModeArg,
    },
    /// Boot an x86_64 Linux bzImage kernel to a serial console.
    Boot(Box<BootArgs>),
    /// One-command Android runner: fetches assets, creates disk, boots, and manages 'default' snapshot.
    Run(Box<RunArgs>),
    /// Manage live VM snapshots via a control socket.
    Snapshot {
        #[command(subcommand)]
        action: SnapshotAction,
    },
    /// Manage configured Android device instances.
    Device {
        #[command(subcommand)]
        action: DeviceAction,
    },
    /// Manage Android image registry and custom x86_64 imports.
    Image {
        #[command(subcommand)]
        action: ImageAction,
    },
}

#[derive(Subcommand)]
enum DeviceAction {
    /// Create a new device instance from a profile and image.
    Create {
        name: String,
        #[arg(long, default_value = "generic-phone")]
        profile: String,
        #[arg(long, default_value = "android9")]
        image: String,
        #[arg(long)]
        ram: Option<String>,
        #[arg(long)]
        cpus: Option<u8>,
        #[arg(long, default_value = "virgl")]
        gpu: String,
        #[arg(long)]
        disk_mb: Option<u64>,
        #[arg(long)]
        resolution: Option<String>,
        #[arg(long)]
        dpi: Option<u32>,
        #[arg(long, default_value = "")]
        cmdline: String,
    },
    /// List configured devices and their runtime status.
    List,
    /// Start a device instance as a background child process.
    Start {
        id: String,
        #[arg(long)]
        headless: bool,
        #[arg(long)]
        snapshot: Option<String>,
    },
    /// Stop a running device instance.
    Stop { id: String },
    /// Delete a stopped device instance.
    Delete { id: String },
    /// Clone a stopped device instance.
    Clone { id: String, new_name: String },
    /// Save a snapshot of a running device instance.
    Snapshot {
        id: String,
        name: String,
        #[arg(long)]
        zstd: bool,
    },
}

#[derive(Subcommand)]
enum ImageAction {
    /// List registered Android images.
    List,
    /// Import an x86_64 ISO or folder (kernel + initrd + system image).
    Import {
        path: PathBuf,
        #[arg(long)]
        name: Option<String>,
    },
    /// Delete a custom image or clear downloaded files for a known image.
    Delete { id: String },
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

#[derive(Clone, Copy, PartialEq, Eq, ValueEnum)]
enum GpuArg {
    Software,
    Virgl,
    VirglCgl,
}

#[derive(Clone, Copy, PartialEq, Eq, ValueEnum)]
enum ImageArg {
    Android9,
    Bliss,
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
        Commands::Run(args) => run_android(*args),
        Commands::Snapshot { action } => run_snapshot(action),
        Commands::Device { action } => run_device_cmd(action),
        Commands::Image { action } => run_image_cmd(action),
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

#[cfg(not(unix))]
fn run_snapshot(_action: SnapshotAction) -> Result<()> {
    anyhow::bail!("live control-socket snapshot is not yet supported on Windows")
}

#[cfg(unix)]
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

fn manager_paths_from_env() -> amulator_manager_core::ManagerPaths {
    if let Some(root) = std::env::var_os("AMULATOR_HOME") {
        amulator_manager_core::ManagerPaths::with_root(root)
    } else {
        amulator_manager_core::ManagerPaths::default_macos()
    }
}

fn run_device_cmd(action: DeviceAction) -> Result<()> {
    use amulator_manager_core::{
        snapshot_device, start_device, stop_device, validate_device_with_image,
        CreateDeviceRequest, DeviceManager, DeviceStatus, ImageRegistry, ProfileCatalog,
    };
    let paths = manager_paths_from_env();
    match action {
        DeviceAction::Create {
            name,
            profile,
            image,
            ram,
            cpus,
            gpu,
            disk_mb,
            resolution,
            dpi,
            cmdline,
        } => {
            let catalog = ProfileCatalog::load_or_seed(&paths)?;
            let prof = catalog
                .find(&profile)
                .ok_or_else(|| anyhow::anyhow!("unknown profile '{profile}'"))?;
            let img = ImageRegistry::get(&paths, &image)?;
            let default_disk = if img.id == "bliss" { 8192 } else { 4096 };
            let dev = DeviceManager::create(
                &paths,
                prof,
                CreateDeviceRequest {
                    name,
                    profile_id: prof.id.clone(),
                    image_id: img.id.clone(),
                    resolution,
                    dpi,
                    ram,
                    cpus,
                    gpu_mode: gpu,
                    data_disk_size_mb: disk_mb.unwrap_or(default_disk),
                    extra_cmdline: cmdline,
                    port_forwards: Vec::new(),
                },
            )?;
            if let Err(e) = validate_device_with_image(&dev, &img) {
                let _ = DeviceManager::delete(&paths, &dev.id);
                return Err(e);
            }
            println!(
                "Created device '{}' (id={}, profile={}, image={}, {} @ {}dpi, {} RAM, {} vCPUs, {})",
                dev.name, dev.id, dev.profile_id, dev.image_id, dev.resolution, dev.dpi, dev.ram, dev.cpus, dev.gpu_mode
            );
            Ok(())
        }
        DeviceAction::List => {
            let devs = DeviceManager::list(&paths)?;
            if devs.is_empty() {
                println!(
                    "No devices configured under {}",
                    paths.devices_dir().display()
                );
                return Ok(());
            }
            for d in devs {
                let st = match DeviceManager::status(&paths, &d.id) {
                    DeviceStatus::Stopped => "stopped".to_string(),
                    DeviceStatus::Booting { pid } => format!("booting (pid {pid})"),
                    DeviceStatus::Running { pid } => format!("running (pid {pid})"),
                };
                println!(
                    "{}\t{}\t{}\t{}\t{}@{}\t{}\t{}",
                    d.id, d.name, st, d.image_id, d.resolution, d.dpi, d.ram, d.gpu_mode
                );
            }
            Ok(())
        }
        DeviceAction::Start {
            id,
            headless,
            snapshot,
        } => {
            let pid = start_device(&paths, &id, headless, snapshot.as_deref())?;
            println!("Started device '{id}' (pid {pid})");
            Ok(())
        }
        DeviceAction::Stop { id } => {
            stop_device(&paths, &id)?;
            println!("Stopped device '{id}'");
            Ok(())
        }
        DeviceAction::Delete { id } => {
            DeviceManager::delete(&paths, &id)?;
            println!("Deleted device '{id}'");
            Ok(())
        }
        DeviceAction::Clone { id, new_name } => {
            let cloned = DeviceManager::clone_device(&paths, &id, &new_name)?;
            println!("Cloned '{id}' -> '{}' (id={})", cloned.name, cloned.id);
            Ok(())
        }
        DeviceAction::Snapshot { id, name, zstd } => {
            let reply = snapshot_device(&paths, &id, &name, zstd)?;
            println!("{reply}");
            Ok(())
        }
    }
}

fn run_image_cmd(action: ImageAction) -> Result<()> {
    use amulator_manager_core::ImageRegistry;
    use std::sync::atomic::AtomicBool;
    let paths = manager_paths_from_env();
    match action {
        ImageAction::List => {
            for img in ImageRegistry::list(&paths)? {
                let ready = if ImageRegistry::is_ready(&paths, &img) {
                    "ready"
                } else {
                    "not-downloaded"
                };
                println!(
                    "{}\t{}\tAndroid {}\t{}\t{}",
                    img.id,
                    img.name,
                    img.android_version,
                    ready,
                    if img.experimental {
                        "experimental"
                    } else {
                        "stable"
                    }
                );
            }
            Ok(())
        }
        ImageAction::Import { path, name } => {
            let cancel = AtomicBool::new(false);
            let img = ImageRegistry::import_from_path(
                &paths,
                &path,
                name.as_deref(),
                &cancel,
                |stage, done, total| {
                    if total > 0 {
                        eprintln!("[import] {stage} ({done}/{total} bytes)");
                    } else {
                        eprintln!("[import] {stage}");
                    }
                },
            )?;
            println!(
                "Imported '{}' (id={}, arch={}, version={}, sha256={})",
                img.name, img.id, img.arch, img.android_version, img.sha256
            );
            Ok(())
        }
        ImageAction::Delete { id } => {
            ImageRegistry::delete(&paths, &id)?;
            println!("Removed image '{id}'");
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

    let hv = HostHypervisor::new();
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
            "missing (fix: ./scripts/codesign.sh target/release/amulator)"
        }
    );

    let angle_ok = Path::new("target/angle-dist/libEGL.dylib").exists()
        && Path::new("target/angle-dist/libGLESv2.dylib").exists();
    let virgl_ok = Path::new("target/virglrenderer-dist/lib/libvirglrenderer.0.dylib").exists()
        || Path::new("target/virglrenderer-dist/lib/libvirglrenderer.dylib").exists();
    println!(
        "[{}] ANGLE Metal   : {}",
        if angle_ok { "PASS" } else { "WARN" },
        if angle_ok {
            "target/angle-dist/{libEGL,libGLESv2}.dylib found"
        } else {
            "missing (VirGL falls back to --gpu software)"
        }
    );
    println!(
        "[{}] virglrenderer : {}",
        if virgl_ok { "PASS" } else { "WARN" },
        if virgl_ok {
            "target/virglrenderer-dist/lib found"
        } else {
            "missing (VirGL falls back to --gpu software)"
        }
    );

    let android_dir = default_android_dir(ImageArg::Android9);
    let iso_ok = android_dir.join("android-x86_64-9.0-r2.iso").exists()
        && android_dir.join("kernel").exists()
        && android_dir.join("initrd.img").exists();
    let data_ok = android_dir.join("data.img").exists();
    println!(
        "[{}] Android image : {} ({})",
        if iso_ok { "PASS" } else { "WARN" },
        if iso_ok {
            "ISO + kernel + initrd present"
        } else {
            "missing (fix: run 'amulator run' or ./scripts/fetch-android-image.sh)"
        },
        android_dir.display()
    );
    println!(
        "[{}] data.img      : {}",
        if data_ok { "PASS" } else { "WARN" },
        if data_ok {
            "present"
        } else {
            "missing (fix: run 'amulator run' or ./scripts/make-data-disk.sh)"
        }
    );

    let snap_root = std::env::var_os("HOME")
        .map(|h| PathBuf::from(h).join(".amulator/snapshots"))
        .unwrap_or_else(|| PathBuf::from(".amulator/snapshots"));
    let mut snaps = Vec::new();
    if let Ok(entries) = std::fs::read_dir(&snap_root) {
        for entry in entries.flatten() {
            if entry.path().join("state.amsnap").exists() {
                snaps.push(entry.file_name().to_string_lossy().into_owned());
            }
        }
    }
    println!(
        "[INFO] snapshots     : {} ({})",
        if snaps.is_empty() {
            "none (run 'amulator run --quick' to create 'default')".to_string()
        } else {
            snaps.join(", ")
        },
        snap_root.display()
    );

    if !hv_supported || !has_entitlement {
        bail!("doctor checks failed");
    }
    Ok(())
}

fn default_android_dir(image: ImageArg) -> PathBuf {
    let (local_rel, home_rel) = match image {
        ImageArg::Android9 => ("target/android", ".amulator/android"),
        ImageArg::Bliss => ("target/android-modern", ".amulator/android-modern"),
    };
    let local = PathBuf::from(local_rel);
    if local.exists() {
        return local;
    }
    std::env::var_os("HOME")
        .map(|h| PathBuf::from(h).join(home_rel))
        .unwrap_or(local)
}

fn ensure_bliss_assets(dir: &Path) -> Result<()> {
    const BLISS_ISO: &str = "Bliss-v16.9.7-x86_64-OFFICIAL-foss-20241011.iso";
    let iso_path = dir.join(BLISS_ISO);
    let kernel_path = dir.join("kernel");
    let initrd_path = dir.join("initrd.img");
    let data_path = dir.join("data.img");

    if !iso_path.exists() || !kernel_path.exists() || !initrd_path.exists() {
        if Path::new("scripts/fetch-android-modern.sh").exists()
            && dir == Path::new("target/android-modern")
        {
            println!("[amulator run] fetching BlissOS 16.9.7 assets...");
            let status = Command::new("bash")
                .arg("scripts/fetch-android-modern.sh")
                .status()
                .context("failed to run scripts/fetch-android-modern.sh")?;
            if !status.success() {
                bail!("scripts/fetch-android-modern.sh failed");
            }
        } else {
            bail!(
                "BlissOS 16.9.7 assets missing in {} (expected kernel, initrd.img, {BLISS_ISO}). Run ./scripts/fetch-android-modern.sh first.",
                dir.display()
            );
        }
    }

    if !data_path.exists() {
        println!(
            "[amulator run] creating 8192 MiB ext4 data disk {}...",
            data_path.display()
        );
        if Path::new("scripts/make-data-disk.sh").exists() {
            let status = Command::new("bash")
                .arg("scripts/make-data-disk.sh")
                .arg(&data_path)
                .arg("8192")
                .status()
                .context("failed to run scripts/make-data-disk.sh")?;
            if !status.success() {
                bail!("scripts/make-data-disk.sh failed");
            }
        } else {
            bail!(
                "data.img missing at {} and scripts/make-data-disk.sh not found",
                data_path.display()
            );
        }
    }
    Ok(())
}

fn ensure_android_assets(dir: &Path) -> Result<()> {
    const ISO_NAME: &str = "android-x86_64-9.0-r2.iso";
    const ISO_URL: &str =
        "https://sourceforge.net/projects/android-x86/files/Release%209.0/android-x86_64-9.0-r2.iso/download";
    const EXPECTED_SHA256: &str =
        "f7eb8fc56f29ad5432335dc054183acf086c539f3990f0b6e9ff58bd6df4604e";

    std::fs::create_dir_all(dir)?;
    let iso_path = dir.join(ISO_NAME);
    let kernel_path = dir.join("kernel");
    let initrd_path = dir.join("initrd.img");
    let data_path = dir.join("data.img");

    if !iso_path.exists() {
        println!("[amulator run] downloading {ISO_NAME} (~921 MiB)...");
        let status = Command::new("curl")
            .args(["-fL", "--progress-bar", "-o"])
            .arg(&iso_path)
            .arg(ISO_URL)
            .status()
            .context("failed to run curl")?;
        if !status.success() {
            let _ = std::fs::remove_file(&iso_path);
            bail!("curl download failed for {ISO_NAME}");
        }
        let shasum = Command::new("shasum")
            .args(["-a", "256"])
            .arg(&iso_path)
            .output()
            .context("failed to run shasum")?;
        let actual = String::from_utf8_lossy(&shasum.stdout)
            .split_whitespace()
            .next()
            .unwrap_or("")
            .to_string();
        if actual != EXPECTED_SHA256 {
            let _ = std::fs::remove_file(&iso_path);
            bail!("{ISO_NAME} SHA-256 mismatch: got {actual}, expected {EXPECTED_SHA256}");
        }
        println!("[amulator run] verified {ISO_NAME} ({actual})");
    }

    if !kernel_path.exists() || !initrd_path.exists() {
        println!("[amulator run] extracting kernel and initrd.img...");
        let status = Command::new("tar")
            .arg("-xf")
            .arg(&iso_path)
            .arg("-C")
            .arg(dir)
            .args(["kernel", "initrd.img"])
            .status()
            .context("failed to run tar")?;
        if !status.success() {
            bail!("failed to extract kernel and initrd.img from {ISO_NAME}");
        }
    }

    if !data_path.exists() {
        println!(
            "[amulator run] creating ext4 data disk {}...",
            data_path.display()
        );
        if Path::new("scripts/make-data-disk.sh").exists() {
            let status = Command::new("bash")
                .arg("scripts/make-data-disk.sh")
                .arg(&data_path)
                .status()
                .context("failed to run scripts/make-data-disk.sh")?;
            if !status.success() {
                bail!("scripts/make-data-disk.sh failed");
            }
        } else {
            bail!(
                "data.img missing at {} and scripts/make-data-disk.sh not found",
                data_path.display()
            );
        }
    }
    Ok(())
}

fn run_android(args: RunArgs) -> Result<()> {
    let is_bliss = args.image == ImageArg::Bliss;
    if is_bliss && args.gpu == Some(GpuArg::Software) {
        bail!("BlissOS 16.9.7 requires --gpu virgl (software rendering is not supported)");
    }

    let dir = args
        .dir
        .clone()
        .unwrap_or_else(|| default_android_dir(args.image));
    let snap_name = if is_bliss { "bliss-default" } else { "default" };
    let default_snap = resolve_snapshot_dir(Path::new(snap_name));
    if args.reset {
        println!(
            "[amulator run] resetting snapshot {} and {}",
            default_snap.display(),
            dir.join("data.img").display()
        );
        let _ = std::fs::remove_dir_all(&default_snap);
        let _ = std::fs::remove_file(dir.join("data.img"));
    }

    if is_bliss {
        ensure_bliss_assets(&dir)?;
    } else {
        ensure_android_assets(&dir)?;
    }

    let forwards = if args.forwards.is_empty() {
        vec!["tcp:5555-:5555".to_string()]
    } else {
        args.forwards
    };

    let saved = EmulatorSettings::load_or_default();
    let ram = args.ram.unwrap_or_else(|| {
        if is_bliss {
            "4G".to_string()
        } else {
            saved.ram.clone()
        }
    });
    let cpus = args.cpus.or(Some(if is_bliss {
        saved.cpus.max(4)
    } else {
        saved.cpus
    }));
    let scale = args.scale.or(Some(saved.scale));
    let mic = args.mic || saved.mic;
    let display = saved.display.clone();

    let use_restore = !args.cold && args.quick && default_snap.join("state.amsnap").exists();
    let gpu_choice = match args.gpu {
        Some(g) => g,
        None if is_bliss => {
            println!("[gpu] using virgl (ANGLE Metal) for BlissOS 16.9.7");
            GpuArg::Virgl
        }
        None if args.quick => {
            println!("[gpu] using software (2D) because --quick was requested (snapshots require software GPU)");
            GpuArg::Software
        }
        None if saved.gpu == "software" => {
            println!("[gpu] using software (2D) from saved settings");
            GpuArg::Software
        }
        None => {
            println!("[gpu] using virgl (ANGLE Metal) for cold boot");
            GpuArg::Virgl
        }
    };
    let hwaccel = match gpu_choice {
        GpuArg::Software => 0,
        GpuArg::Virgl | GpuArg::VirglCgl => 1,
    };
    let iso_name = if is_bliss {
        "Bliss-v16.9.7-x86_64-OFFICIAL-foss-20241011.iso"
    } else {
        "android-x86_64-9.0-r2.iso"
    };

    if use_restore {
        println!(
            "[amulator run] restoring '{}' snapshot from {}...",
            snap_name,
            default_snap.display()
        );
        return run_boot(BootArgs {
            kernel: None,
            initrd: None,
            disks: vec![
                format!("{}:ro", dir.join(iso_name).display()),
                dir.join("data.img").to_string_lossy().into_owned(),
            ],
            ro: false,
            ram,
            forwards,
            transport: TransportArg::Pci,
            cpus,
            display,
            gpu: Some(gpu_choice),
            gpu_trace: None,
            gpu_debug_overlay: false,
            headless: args.headless,
            stats: false,
            exec: None,
            script: None,
            cmdline: String::new(),
            control: Some(args.control),
            restore: Some(default_snap),
            quick: args.quick,
            verify_images: args.verify_images,
            mic,
            scale,
        });
    }

    // Cold boot (optionally saving 'default' snapshot once sys.boot_completed=1 if --quick).
    let stop_saver = Arc::new(AtomicBool::new(false));
    let saver_handle = if args.quick {
        let stop_c = stop_saver.clone();
        let sock_c = args.control.clone();
        let snap_c = default_snap.clone();
        Some(std::thread::spawn(move || {
            let Some(adb) = find_adb_binary() else {
                eprintln!("[amulator run] adb not found; skipping auto-save of 'default' snapshot");
                return;
            };
            let _ = Command::new(&adb)
                .args(["disconnect", "127.0.0.1:5555"])
                .output();
            let t0 = std::time::Instant::now();
            while !stop_c.load(Ordering::Acquire) && t0.elapsed().as_secs() < 120 {
                let _ = Command::new(&adb)
                    .args(["connect", "127.0.0.1:5555"])
                    .output();
                let ok = Command::new(&adb)
                    .args([
                        "-s",
                        "127.0.0.1:5555",
                        "shell",
                        "getprop",
                        "sys.boot_completed",
                    ])
                    .output()
                    .ok()
                    .is_some_and(|o| String::from_utf8_lossy(&o.stdout).trim() == "1");
                if ok {
                    std::thread::sleep(std::time::Duration::from_secs(5));
                    #[cfg(unix)]
                    if !stop_c.load(Ordering::Acquire) {
                        drop_guest_caches();
                        if let Ok(mut stream) = std::os::unix::net::UnixStream::connect(&sock_c) {
                            use std::io::{BufRead, BufReader};
                            let _ = writeln!(stream, "save {}", snap_c.display());
                            let mut reply = String::new();
                            let _ = BufReader::new(stream).read_line(&mut reply);
                            eprintln!("[amulator run] auto-saved 'default': {}", reply.trim());
                        }
                    }
                    break;
                }
                std::thread::sleep(std::time::Duration::from_secs(1));
            }
        }))
    } else {
        None
    };

    let cmdline = if is_bliss {
        format!(
            "root=/dev/ram0 androidboot.selinux=permissive SRC=/ DATA=/dev/vdb HWC=drm_minigbm GRALLOC=minigbm_arcvm video={display} NO_SUSPEND=1 SETUPWIZARD=0 quiet mitigations=off tsc=reliable"
        )
    } else {
        format!(
            "root=/dev/ram0 androidboot.selinux=permissive SRC=/ DATA=/dev/vdb HWACCEL={hwaccel} VIRT_WIFI=0 video={display} quiet mitigations=off tsc=reliable"
        )
    };

    let res = run_boot(BootArgs {
        kernel: Some(dir.join("kernel")),
        initrd: Some(dir.join("initrd.img")),
        disks: vec![
            format!("{}:ro", dir.join(iso_name).display()),
            dir.join("data.img").to_string_lossy().into_owned(),
        ],
        ro: false,
        ram,
        forwards,
        transport: TransportArg::Pci,
        cpus,
        display: display.clone(),
        gpu: Some(gpu_choice),
        gpu_trace: None,
        gpu_debug_overlay: false,
        headless: args.headless,
        stats: false,
        exec: None,
        script: None,
        cmdline,
        control: Some(args.control),
        restore: None,
        quick: args.quick,
        verify_images: args.verify_images,
        mic,
        scale,
    });
    stop_saver.store(true, Ordering::Release);
    if let Some(h) = saver_handle {
        let _ = h.join();
    }
    res
}

fn run_test(mode: ModeArg) -> Result<()> {
    let hv = HostHypervisor::new();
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
    let hv = HostHypervisor::new();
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
        None if args.quick => {
            println!("[gpu] using software (2D) because --quick was requested (snapshots require software GPU)");
            GpuMode::Software
        }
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
        verify_images: args.verify_images,
        enable_mic: args.mic,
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
            let hv = HostHypervisor::new();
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
            if let Err(ref e) = res {
                eprintln!("amulator-vmm error: {e:#}");
            }
            vmm_sink.request_quit();
            res
        })?;

    let adb_port = adb_host_port(&args.forwards);
    let stop_boot_tweak = Arc::new(AtomicBool::new(false));
    let tweak_stop = stop_boot_tweak.clone();
    let boot_sink = sink.clone();
    let boot_tweak_handle = std::thread::spawn(move || {
        ensure_screen_stay_awake(adb_port, &tweak_stop, &boot_sink);
    });

    let banner_sink = sink.clone();
    let restart_requested = Arc::new(AtomicBool::new(false));
    let restart_flag = restart_requested.clone();
    let restart_sock = args.control.clone();
    let mut settings = EmulatorSettings::load_or_default();
    if let Some(s) = args.scale {
        settings.scale = s;
    }
    settings.display = args.display.clone();
    if let Some(c) = args.cpus {
        settings.cpus = c;
    }
    settings.ram = args.ram.clone();
    settings.mic = args.mic;
    if let Some(g) = args.gpu {
        settings.gpu = match g {
            GpuArg::Software => "software",
            GpuArg::Virgl | GpuArg::VirglCgl => "virgl",
        }
        .to_string();
    }
    let screenshot_dir = settings.screenshot_dir.clone();
    let diag_summary = format!(
        "Amulator {}\nOS: {}\nHVF: {}\nGPU: {}\nDisplay: {}\nRAM: {}\nvCPUs: {}\n",
        env!("CARGO_PKG_VERSION"),
        sysctl_str(c"kern.osproductversion").unwrap_or_default(),
        sysctl_str(c"kern.hv_support").unwrap_or_default(),
        settings.gpu,
        settings.display,
        settings.ram,
        settings.cpus
    );
    run_window_loop_with_settings(
        "Amulator",
        display_width,
        display_height,
        args.scale,
        settings,
        sink.clone(),
        move |ev| match ev {
            DisplayInputEvent::PasteClipboard => {
                let b = banner_sink.clone();
                std::thread::spawn(move || handle_clipboard_paste(adb_port, &b));
            }
            DisplayInputEvent::Power => {
                let tx = input_tx.clone();
                std::thread::spawn(move || {
                    let _ = tx.send(DisplayInputEvent::Key {
                        keycode: 116, // KEY_POWER
                        pressed: true,
                    });
                    std::thread::sleep(std::time::Duration::from_millis(50));
                    let _ = tx.send(DisplayInputEvent::Key {
                        keycode: 116,
                        pressed: false,
                    });
                });
            }
            DisplayInputEvent::PowerLongPress => {
                let tx = input_tx.clone();
                std::thread::spawn(move || {
                    let _ = tx.send(DisplayInputEvent::Key {
                        keycode: 116, // KEY_POWER long-press
                        pressed: true,
                    });
                    std::thread::sleep(std::time::Duration::from_millis(750));
                    let _ = tx.send(DisplayInputEvent::Key {
                        keycode: 116,
                        pressed: false,
                    });
                });
            }
            DisplayInputEvent::Recents => {
                let tx = input_tx.clone();
                std::thread::spawn(move || {
                    let _ = tx.send(DisplayInputEvent::Key {
                        keycode: 580, // KEY_APPSELECT (Recents)
                        pressed: true,
                    });
                    std::thread::sleep(std::time::Duration::from_millis(40));
                    let _ = tx.send(DisplayInputEvent::Key {
                        keycode: 580,
                        pressed: false,
                    });
                });
            }
            DisplayInputEvent::DropFile(path) => {
                let b = banner_sink.clone();
                std::thread::spawn(move || handle_dropped_file(adb_port, &path, &b));
            }
            DisplayInputEvent::Battery { level, ac } => {
                let b = banner_sink.clone();
                std::thread::spawn(move || apply_guest_battery(adb_port, level, ac, Some(&b)));
            }
            DisplayInputEvent::Location { lat, lon } => {
                let b = banner_sink.clone();
                std::thread::spawn(move || apply_guest_location(adb_port, lat, lon, &b));
            }
            DisplayInputEvent::Screenshot => {
                let b = banner_sink.clone();
                let dir = screenshot_dir.clone();
                std::thread::spawn(move || handle_screenshot(adb_port, &b, &dir));
            }
            DisplayInputEvent::SaveSnapshot => {
                let b = banner_sink.clone();
                let sock = restart_sock.clone();
                std::thread::spawn(move || handle_quick_snapshot(&b, sock.as_deref()));
            }
            DisplayInputEvent::CopyDiagnostics => {
                let b = banner_sink.clone();
                let summary = diag_summary.clone();
                std::thread::spawn(move || {
                    if let Ok(mut ch) = Command::new("pbcopy")
                        .stdin(std::process::Stdio::piped())
                        .spawn()
                    {
                        if let Some(mut stdin) = ch.stdin.take() {
                            let _ = stdin.write_all(summary.as_bytes());
                        }
                        let _ = ch.wait();
                        b.set_status_banner("Diagnostic report copied");
                    }
                });
            }
            DisplayInputEvent::SaveSettings(_) => {}
            DisplayInputEvent::RestartEmulator => {
                restart_flag.store(true, Ordering::Release);
                #[cfg(unix)]
                if let Some(ref sock) = restart_sock {
                    if let Ok(mut stream) = std::os::unix::net::UnixStream::connect(sock) {
                        let _ = stream.write_all(b"quit\n");
                    }
                }
                #[cfg(not(unix))]
                let _ = &restart_sock;
                banner_sink.request_quit();
            }
            other => {
                let _ = input_tx.send(other);
            }
        },
    )
    .map_err(|e| anyhow::anyhow!("display window error: {e}"))?;

    stop_boot_tweak.store(true, Ordering::Release);
    let _ = boot_tweak_handle.join();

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
    if restart_requested.load(Ordering::Acquire) {
        if let Ok(exe) = std::env::current_exe() {
            let saved = EmulatorSettings::load_or_default();
            let next_args = rewrite_restart_args(std::env::args_os().skip(1), &saved);
            #[cfg(unix)]
            {
                use std::os::unix::process::CommandExt;
                let err = Command::new(exe).args(next_args).exec();
                eprintln!("[amulator] restart failed: {err}");
            }
            #[cfg(not(unix))]
            {
                if let Err(err) = Command::new(exe).args(next_args).spawn() {
                    eprintln!("[amulator] restart failed: {err}");
                }
            }
        }
    }
    Ok(())
}

fn sysctl_str(name: &std::ffi::CStr) -> Option<String> {
    #[cfg(target_os = "macos")]
    {
        amulator_hv::hvf::sysctl_string(name)
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = name;
        None
    }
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

#[cfg(unix)]
static HAS_ORIG_TERMIOS: AtomicBool = AtomicBool::new(false);
#[cfg(unix)]
static mut ORIG_TERMIOS: std::mem::MaybeUninit<libc::termios> = std::mem::MaybeUninit::uninit();

#[cfg(unix)]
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

#[cfg(unix)]
struct RawTerminalGuard {
    active: bool,
}

#[cfg(unix)]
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

#[cfg(unix)]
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

#[cfg(not(unix))]
struct RawTerminalGuard;

#[cfg(not(unix))]
impl RawTerminalGuard {
    fn enter() -> Self {
        Self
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

fn is_apk_file(path: &std::path::Path) -> bool {
    path.is_file()
        && path
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("apk"))
}

fn escape_adb_input_text(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        match ch {
            ' ' | '\t' | '\n' | '\r' => out.push_str("%s"),
            '\'' => out.push_str("'\\''"),
            c if c.is_ascii() && !c.is_ascii_control() => out.push(c),
            _ => {}
        }
        if out.len() >= 4096 {
            break;
        }
    }
    out
}

fn adb_host_port(forwards: &[String]) -> u16 {
    for fwd in forwards {
        if let Some(rest) = fwd.strip_prefix("tcp:") {
            if let Some((host, guest)) = rest.split_once("-:") {
                if guest.trim() == "5555" {
                    if let Ok(port) = host.trim().parse::<u16>() {
                        return port;
                    }
                }
            }
        }
    }
    5555
}

fn ensure_screen_stay_awake(
    adb_port: u16,
    stop: &AtomicBool,
    sink: &amulator_display::WindowDisplaySink,
) {
    let Some(adb) = find_adb_binary() else {
        for _ in 0..25 {
            if stop.load(Ordering::Acquire) {
                return;
            }
            std::thread::sleep(std::time::Duration::from_secs(1));
        }
        sink.set_guest_ready(true);
        return;
    };
    let target = format!("127.0.0.1:{adb_port}");
    let t0 = std::time::Instant::now();
    let mut battery_init = false;
    while !stop.load(Ordering::Acquire) && t0.elapsed().as_secs() < 90 {
        let _ = Command::new(&adb).args(["connect", &target]).output();
        if !battery_init {
            battery_init = Command::new(&adb)
                .args([
                    "-s",
                    &target,
                    "shell",
                    "cmd battery set present 1 && cmd battery set level 100 && cmd battery set ac 1 && cmd battery set status 5",
                ])
                .output()
                .is_ok_and(|o| o.status.success());
        }
        let booted = Command::new(&adb)
            .args(["-s", &target, "shell", "getprop", "sys.boot_completed"])
            .output()
            .ok()
            .is_some_and(|o| String::from_utf8_lossy(&o.stdout).trim() == "1");
        if booted {
            sink.set_guest_ready(true);
            let cur = Command::new(&adb)
                .args([
                    "-s",
                    &target,
                    "shell",
                    "settings",
                    "get",
                    "system",
                    "screen_off_timeout",
                ])
                .output()
                .ok()
                .and_then(|o| {
                    String::from_utf8_lossy(&o.stdout)
                        .trim()
                        .parse::<u64>()
                        .ok()
                });
            if cur.is_none_or(|ms| ms <= 60_000) {
                let _ = Command::new(&adb)
                    .args([
                        "-s",
                        &target,
                        "shell",
                        "settings",
                        "put",
                        "system",
                        "screen_off_timeout",
                        "1800000",
                    ])
                    .output();
            }
            if !battery_init {
                apply_guest_battery(adb_port, 100, true, None);
            }
            return;
        }
        std::thread::sleep(std::time::Duration::from_secs(1));
    }
    if !stop.load(Ordering::Acquire) && sink.frame_count() > 0 {
        sink.set_guest_ready(true);
    }
}

fn apply_guest_battery(
    adb_port: u16,
    level: u8,
    ac: bool,
    banner: Option<&amulator_display::WindowDisplaySink>,
) {
    let Some(adb) = find_adb_binary() else {
        if let Some(b) = banner {
            b.set_status_banner("Battery requires adb");
        }
        return;
    };
    let target = format!("127.0.0.1:{adb_port}");
    let _ = Command::new(&adb).args(["connect", &target]).output();
    let status = if ac {
        if level >= 100 {
            5
        } else {
            2
        }
    } else {
        3
    };
    let cmd_str = format!(
        "cmd battery set present 1 && cmd battery set level {level} && cmd battery set ac {} && cmd battery set status {status}",
        u8::from(ac)
    );
    let ok = Command::new(&adb)
        .args(["-s", &target, "shell", &cmd_str])
        .output()
        .is_ok_and(|o| o.status.success());
    if let Some(b) = banner {
        if ok {
            let src = if ac { "AC" } else { "Discharging" };
            b.set_status_banner(format!("Battery {level}% ({src})"));
        } else {
            b.set_status_banner("Battery update failed (guest not ready)");
        }
    }
}

fn apply_guest_location(
    adb_port: u16,
    lat: f64,
    lon: f64,
    banner: &amulator_display::WindowDisplaySink,
) {
    let Some(adb) = find_adb_binary() else {
        banner.set_status_banner("Location requires adb");
        return;
    };
    let target = format!("127.0.0.1:{adb_port}");
    let _ = Command::new(&adb).args(["connect", &target]).output();
    let cmd_str = format!(
        "appops set com.android.shell android:mock_location allow && (cmd location providers add-test-provider gps 2>/dev/null || true) && cmd location providers set-test-provider-enabled gps true && cmd location providers set-test-provider-location gps --location {lat:.6},{lon:.6}"
    );
    let ok = Command::new(&adb)
        .args(["-s", &target, "shell", &cmd_str])
        .output()
        .is_ok_and(|o| o.status.success());
    if ok {
        banner.set_status_banner(format!("Location {lat:.4}, {lon:.4}"));
    } else {
        banner.set_status_banner("Location failed (requires Android 12+ guest)");
    }
}

fn rewrite_restart_args<I>(args: I, saved: &EmulatorSettings) -> Vec<std::ffi::OsString>
where
    I: IntoIterator<Item = std::ffi::OsString>,
{
    let raw: Vec<String> = args
        .into_iter()
        .map(|s| s.to_string_lossy().into_owned())
        .collect();
    let mut out: Vec<std::ffi::OsString> = Vec::with_capacity(raw.len() + 2);
    let mut i = 0;
    let hwaccel = if saved.gpu == "software" { 0 } else { 1 };
    let mut has_mic = false;
    while i < raw.len() {
        let arg = &raw[i];
        let next = raw.get(i + 1).map(String::as_str);
        match (arg.as_str(), next) {
            ("--display", Some(_)) => {
                out.push("--display".into());
                out.push(saved.display.clone().into());
                i += 2;
            }
            ("--gpu", Some(_)) => {
                out.push("--gpu".into());
                out.push(saved.gpu.clone().into());
                i += 2;
            }
            ("--cpus", Some(_)) => {
                out.push("--cpus".into());
                out.push(saved.cpus.to_string().into());
                i += 2;
            }
            ("--ram", Some(_)) => {
                out.push("--ram".into());
                out.push(saved.ram.clone().into());
                i += 2;
            }
            ("--scale", Some(_)) => {
                out.push("--scale".into());
                out.push(format!("{:.2}", saved.scale).into());
                i += 2;
            }
            ("--mic", _) => {
                has_mic = true;
                if saved.mic {
                    out.push("--mic".into());
                }
                i += 1;
            }
            ("--cmdline", Some(cmd)) => {
                let updated: Vec<String> = cmd
                    .split_whitespace()
                    .map(|tok| {
                        if tok.starts_with("video=") {
                            format!("video={}", saved.display)
                        } else if tok.starts_with("HWACCEL=") {
                            format!("HWACCEL={hwaccel}")
                        } else {
                            tok.to_string()
                        }
                    })
                    .collect();
                out.push("--cmdline".into());
                out.push(updated.join(" ").into());
                i += 2;
            }
            _ => {
                out.push(arg.into());
                i += 1;
            }
        }
    }
    if saved.mic && !has_mic {
        out.push("--mic".into());
    }
    out
}

fn handle_clipboard_paste(adb_port: u16, sink: &WindowDisplaySink) {
    let Some(adb) = find_adb_binary() else {
        sink.set_status_banner("Paste failed: adb not found");
        return;
    };
    let Ok(pb) = Command::new("pbpaste").output() else {
        sink.set_status_banner("Paste failed: pbpaste error");
        return;
    };
    let raw = String::from_utf8_lossy(&pb.stdout);
    let escaped = escape_adb_input_text(&raw);
    if escaped.is_empty() {
        sink.set_status_banner("Clipboard empty (ASCII only)");
        return;
    }
    let target = format!("127.0.0.1:{adb_port}");
    let _ = Command::new(&adb).args(["connect", &target]).output();
    let cmd = format!("input text '{escaped}'");
    match Command::new(&adb)
        .args(["-s", &target, "shell", &cmd])
        .output()
    {
        Ok(o) if o.status.success() => sink.set_status_banner("Clipboard pasted"),
        Ok(o) => {
            let err = String::from_utf8_lossy(&o.stderr);
            let line = err.lines().next().unwrap_or("adb error");
            sink.set_status_banner(format!("Paste failed: {line}"));
        }
        Err(e) => sink.set_status_banner(format!("Paste failed: {e}")),
    }
}

fn handle_screenshot(adb_port: u16, sink: &WindowDisplaySink, dir: &str) {
    let ts = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let out_dir = PathBuf::from(dir);
    let _ = std::fs::create_dir_all(&out_dir);
    let out_path = out_dir.join(format!("amulator-{ts}.png"));

    let saved = if let Some((w, h, rgba)) = sink.snapshot_rgba() {
        amulator_display::write_png_rgba(&out_path, w, h, &rgba).is_ok()
    } else if let Some(adb) = find_adb_binary() {
        let target = format!("127.0.0.1:{adb_port}");
        let _ = Command::new(&adb).args(["connect", &target]).output();
        Command::new(&adb)
            .args(["-s", &target, "exec-out", "screencap", "-p"])
            .output()
            .ok()
            .filter(|o| o.status.success() && !o.stdout.is_empty())
            .is_some_and(|o| std::fs::write(&out_path, &o.stdout).is_ok())
    } else {
        false
    };

    if saved {
        let script = format!(
            "set the clipboard to (read (POSIX file \"{}\") as «class PNGf»)",
            out_path.display()
        );
        let _ = Command::new("osascript").args(["-e", &script]).output();
        sink.set_status_banner(format!("Screenshot saved & copied: {}", out_path.display()));
    } else {
        sink.set_status_banner("Screenshot failed: no scanout frame");
    }
}

fn handle_quick_snapshot(sink: &WindowDisplaySink, control: Option<&std::path::Path>) {
    let Some(sock) = control else {
        sink.set_status_banner("Snapshot unavailable (no control socket)");
        return;
    };
    let dir = resolve_snapshot_dir(Path::new("quick"));
    let _ = std::fs::create_dir_all(&dir);
    #[cfg(unix)]
    if let Ok(mut stream) = std::os::unix::net::UnixStream::connect(sock) {
        use std::io::{BufRead, BufReader};
        let _ = writeln!(stream, "v1 snapshot save --zstd {}", dir.display());
        let mut reply = String::new();
        let _ = BufReader::new(stream).read_line(&mut reply);
        sink.set_status_banner(format!("Snapshot: {}", reply.trim()));
    } else {
        sink.set_status_banner("Snapshot failed: control socket unreachable");
    }
    #[cfg(not(unix))]
    {
        let _ = sock;
        sink.set_status_banner("Snapshot failed: control socket unsupported on Windows");
    }
}

fn handle_dropped_file(adb_port: u16, path: &std::path::Path, sink: &WindowDisplaySink) {
    let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("file");
    let Some(adb) = find_adb_binary() else {
        sink.set_install_error("Transfer failed: adb not found");
        return;
    };
    let target = format!("127.0.0.1:{adb_port}");
    let _ = Command::new(&adb).args(["connect", &target]).output();

    if is_apk_file(path) {
        sink.set_install_installing(name);
        match Command::new(&adb)
            .args(["-s", &target, "install", "-r"])
            .arg(path)
            .output()
        {
            Ok(o) if o.status.success() => sink.set_install_success(name),
            Ok(o) => {
                let err = String::from_utf8_lossy(&o.stderr);
                let out = String::from_utf8_lossy(&o.stdout);
                let line = err
                    .lines()
                    .chain(out.lines())
                    .find(|l| !l.trim().is_empty())
                    .unwrap_or("adb install error");
                sink.set_install_error(&format!("Install failed: {line}"));
            }
            Err(e) => sink.set_install_error(&format!("Install failed: {e}")),
        }
    } else {
        sink.set_install_installing(name);
        let remote = format!("/sdcard/Download/{name}");
        match Command::new(&adb)
            .args(["-s", &target, "push"])
            .arg(path)
            .arg(&remote)
            .output()
        {
            Ok(o) if o.status.success() => {
                sink.set_install_success(&format!("{name} -> /sdcard/Download"))
            }
            Ok(o) => {
                let err = String::from_utf8_lossy(&o.stderr);
                let line = err.lines().next().unwrap_or("adb push error");
                sink.set_install_error(&format!("Push failed: {line}"));
            }
            Err(e) => sink.set_install_error(&format!("Push failed: {e}")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn escape_adb_input_neutralizes_shell_metachars() {
        assert_eq!(escape_adb_input_text("hello world"), "hello%sworld");
        assert_eq!(
            escape_adb_input_text("a'; rm -rf /; $(id) `uname`"),
            "a'\\'';%srm%s-rf%s/;%s$(id)%s`uname`"
        );
        assert_eq!(escape_adb_input_text("hi\n\tthere"), "hi%s%sthere");
    }

    #[test]
    fn apk_validation_rejects_non_apk() {
        let dir = std::env::temp_dir();
        let txt = dir.join("amulator_test_not_apk.txt");
        let apk = dir.join("amulator_test_app.APK");
        std::fs::write(&txt, b"hi").unwrap();
        std::fs::write(&apk, b"pk").unwrap();
        assert!(!is_apk_file(&txt));
        assert!(is_apk_file(&apk));
        assert!(!is_apk_file(&dir));
        let _ = std::fs::remove_file(&txt);
        let _ = std::fs::remove_file(&apk);
    }

    #[test]
    fn rewrite_restart_args_updates_display_and_cmdline() {
        assert_eq!(adb_host_port(&["tcp:5557-:5555".into()]), 5557);
        assert_eq!(adb_host_port(&[]), 5555);
        let saved = EmulatorSettings {
            gpu: "software".into(),
            display: "1920x1080".into(),
            scale: 0.75,
            cpus: 4,
            ram: "4G".into(),
            mic: true,
            ..EmulatorSettings::default()
        };
        let orig: Vec<std::ffi::OsString> = [
            "boot",
            "--display",
            "1080x1920",
            "--gpu",
            "virgl",
            "--cmdline",
            "SRC=/ video=1080x1920 HWACCEL=1 quiet",
        ]
        .into_iter()
        .map(Into::into)
        .collect();
        let out: Vec<String> = rewrite_restart_args(orig, &saved)
            .into_iter()
            .map(|s| s.to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            out,
            vec![
                "boot",
                "--display",
                "1920x1080",
                "--gpu",
                "software",
                "--cmdline",
                "SRC=/ video=1920x1080 HWACCEL=0 quiet",
                "--mic",
            ]
        );
    }
}

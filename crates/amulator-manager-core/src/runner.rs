use std::fs::OpenOptions;
use std::io::Write;
#[cfg(unix)]
use std::io::{BufRead, BufReader};
#[cfg(unix)]
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use anyhow::{Context, Result};

use crate::device::{is_pid_alive, DeviceConfig, DeviceManager, DeviceStatus};
use crate::image::{ImageConfig, ImageRegistry};
use crate::paths::ManagerPaths;
use crate::profile::{ensure_initrd_profile_hook, profile_cmdline_args, ProfileCatalog};
use crate::settings::detect_adb_path;
use crate::validate::{parse_ram_mb, validate_safe_id};

#[derive(Debug, Clone)]
pub struct DoctorCheck {
    pub name: String,
    pub ok: bool,
    pub detail: String,
    pub fix_hint: String,
}

#[derive(Debug, Clone)]
pub struct DoctorReport {
    pub checks: Vec<DoctorCheck>,
}

pub fn find_amulator_binary() -> Option<PathBuf> {
    let bin_name = format!("amulator{}", std::env::consts::EXE_SUFFIX);
    if let Ok(exe) = std::env::current_exe() {
        if exe
            .file_name()
            .and_then(|s| s.to_str())
            .is_some_and(|n| n.eq_ignore_ascii_case(&bin_name))
        {
            return Some(exe);
        }
        if let Some(sib) = exe.parent().map(|p| p.join(&bin_name)) {
            if sib.exists() {
                return Some(sib);
            }
        }
    }
    for rel in [
        format!("target/release/{bin_name}"),
        format!("target/debug/{bin_name}"),
    ] {
        let p = PathBuf::from(rel);
        if p.exists() {
            return Some(p);
        }
    }
    #[cfg(unix)]
    if let Ok(out) = Command::new("which").arg("amulator").output() {
        if out.status.success() {
            let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
            if !s.is_empty() {
                return Some(PathBuf::from(s));
            }
        }
    }
    None
}

pub fn find_mke2fs() -> Option<PathBuf> {
    for cand in [
        "/opt/homebrew/opt/e2fsprogs/sbin/mke2fs",
        "/usr/local/opt/e2fsprogs/sbin/mke2fs",
    ] {
        let p = PathBuf::from(cand);
        if p.exists() {
            return Some(p);
        }
    }
    if let Ok(out) = Command::new("which").arg("mke2fs").output() {
        if out.status.success() {
            let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
            if !s.is_empty() {
                return Some(PathBuf::from(s));
            }
        }
    }
    None
}

pub fn ensure_device_disk(paths: &ManagerPaths, dev: &DeviceConfig) -> Result<PathBuf> {
    let disk_path = paths.device_data_disk(&dev.id)?;
    if disk_path.exists() {
        return Ok(disk_path);
    }
    if let Some(parent) = disk_path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let script = Path::new("scripts/make-data-disk.sh");
    if script.exists() {
        let out = Command::new("bash")
            .arg(script)
            .arg(&disk_path)
            .arg(dev.data_disk_size_mb.to_string())
            .output()
            .context("failed to run scripts/make-data-disk.sh")?;
        if !out.status.success() {
            anyhow::bail!(
                "make-data-disk.sh failed: {}",
                String::from_utf8_lossy(&out.stderr)
            );
        }
        return Ok(disk_path);
    }
    let Some(mke2fs) = find_mke2fs() else {
        crate::ext2::format_ext2_image(&disk_path, dev.data_disk_size_mb * 1024 * 1024)?;
        return Ok(disk_path);
    };
    let f = std::fs::File::create(&disk_path)?;
    f.set_len(dev.data_disk_size_mb * 1024 * 1024)?;
    let out = Command::new(mke2fs)
        .args(["-t", "ext4", "-L", "data", "-F", "-q"])
        .arg(&disk_path)
        .output()?;
    if !out.status.success() {
        let _ = std::fs::remove_file(&disk_path);
        anyhow::bail!("mke2fs failed: {}", String::from_utf8_lossy(&out.stderr));
    }
    Ok(disk_path)
}

pub fn validate_device_with_image(dev: &DeviceConfig, img: &ImageConfig) -> Result<()> {
    if !img.supports_gpu(&dev.gpu_mode) {
        anyhow::bail!(
            "image '{}' does not support GPU mode '{}' (supported: {})",
            img.name,
            dev.gpu_mode,
            img.gpu_modes.join(", ")
        );
    }
    let dev_ram = parse_ram_mb(&dev.ram)?;
    let min_ram = parse_ram_mb(&img.min_ram)?;
    if dev_ram < min_ram {
        anyhow::bail!(
            "image '{}' requires at least {} RAM (device has {})",
            img.name,
            img.min_ram,
            dev.ram
        );
    }
    Ok(())
}

pub fn start_device(
    paths: &ManagerPaths,
    id: &str,
    headless: bool,
    snapshot_name: Option<&str>,
) -> Result<u32> {
    if !matches!(DeviceManager::status(paths, id), DeviceStatus::Stopped) {
        anyhow::bail!("device '{id}' is already running");
    }
    let dev = DeviceManager::get(paths, id)?;
    let img = ImageRegistry::get(paths, &dev.image_id)?;
    validate_device_with_image(&dev, &img)?;

    let files = ImageRegistry::resolve_files(paths, &img)
        .ok_or_else(|| anyhow::anyhow!("image '{}' is not downloaded yet", img.name))?;
    ensure_initrd_profile_hook(&files.initrd)?;
    let disk_path = ensure_device_disk(paths, &dev)?;

    let catalog = ProfileCatalog::load_or_seed(paths)?;
    let profile = catalog
        .find(&dev.profile_id)
        .ok_or_else(|| anyhow::anyhow!("profile '{}' not found", dev.profile_id))?;

    let bin = find_amulator_binary().ok_or_else(|| {
        anyhow::anyhow!("amulator binary not found; run cargo build --release -p amulator-cli")
    })?;

    let ctrl_sock = DeviceManager::control_socket_path(paths, id)?;
    let _ = std::fs::remove_file(&ctrl_sock);
    let log_path = DeviceManager::log_file_path(paths, id)?;
    let log_file = OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .open(&log_path)?;
    let log_err = log_file.try_clone()?;

    let mut cmd = Command::new(&bin);
    cmd.arg("boot");
    if let Some(snap) = snapshot_name {
        validate_safe_id(snap)?;
        let snap_dir = paths.device_snapshots_dir(id)?.join(snap);
        if !snap_dir.join("state.amsnap").exists() {
            anyhow::bail!("snapshot '{snap}' not found for device '{id}'");
        }
        cmd.arg("--restore").arg(snap_dir);
    } else {
        cmd.arg("--kernel").arg(&files.kernel);
        cmd.arg("--initrd").arg(&files.initrd);
    }

    let mut full_cmdline = format!(
        "{} {}",
        img.build_base_cmdline(&dev.gpu_mode),
        profile_cmdline_args(profile, &dev.resolution, dev.dpi)
    );
    if !dev.extra_cmdline.trim().is_empty() {
        full_cmdline.push(' ');
        full_cmdline.push_str(dev.extra_cmdline.trim());
    }

    cmd.arg("--disk")
        .arg(format!("{}:ro", files.disk_ro.display()))
        .arg("--disk")
        .arg(&disk_path)
        .arg("--ram")
        .arg(&dev.ram)
        .arg("--cpus")
        .arg(dev.cpus.to_string())
        .arg("--gpu")
        .arg(&dev.gpu_mode)
        .arg("--display")
        .arg(&dev.resolution)
        .arg("--transport")
        .arg("pci")
        .arg("--control")
        .arg(&ctrl_sock)
        .arg("--cmdline")
        .arg(full_cmdline);

    for fwd in &dev.port_forwards {
        cmd.arg("--forward").arg(fwd);
    }
    if headless {
        cmd.arg("--headless");
    }

    cmd.stdout(Stdio::from(log_file))
        .stderr(Stdio::from(log_err));

    let child = cmd
        .spawn()
        .with_context(|| format!("failed to spawn {}", bin.display()))?;
    let pid = child.id();
    std::fs::write(DeviceManager::pid_file_path(paths, id)?, pid.to_string())?;
    Ok(pid)
}

pub fn stop_device(paths: &ManagerPaths, id: &str) -> Result<()> {
    let status = DeviceManager::status(paths, id);
    let pid = match status {
        DeviceStatus::Stopped => anyhow::bail!("device '{id}' is not running"),
        DeviceStatus::Booting { pid } | DeviceStatus::Running { pid } => pid,
    };
    #[cfg(unix)]
    if let Ok(sock) = DeviceManager::control_socket_path(paths, id) {
        if let Ok(mut stream) = UnixStream::connect(&sock) {
            let _ = stream.write_all(b"quit\n");
            for _ in 0..20 {
                if !is_pid_alive(pid) {
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(100));
            }
        }
    }
    #[cfg(unix)]
    {
        if is_pid_alive(pid) {
            // SAFETY: `pid` was verified alive and belongs to this device's tracked child process.
            unsafe {
                libc::kill(pid as libc::pid_t, libc::SIGTERM);
            }
            for _ in 0..10 {
                if !is_pid_alive(pid) {
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(100));
            }
        }
        if is_pid_alive(pid) {
            // SAFETY: fallback SIGKILL if SIGTERM did not exit within 1s.
            unsafe {
                libc::kill(pid as libc::pid_t, libc::SIGKILL);
            }
        }
    }
    #[cfg(not(unix))]
    {
        let _ = Command::new("taskkill")
            .args(["/PID", &pid.to_string(), "/F"])
            .status();
    }
    if let Ok(pid_path) = DeviceManager::pid_file_path(paths, id) {
        let _ = std::fs::remove_file(pid_path);
    }
    if let Ok(sock) = DeviceManager::control_socket_path(paths, id) {
        let _ = std::fs::remove_file(sock);
    }
    Ok(())
}

pub fn snapshot_device(
    paths: &ManagerPaths,
    id: &str,
    snap_name: &str,
    zstd: bool,
) -> Result<String> {
    validate_safe_id(snap_name)?;
    if !matches!(
        DeviceManager::status(paths, id),
        DeviceStatus::Running { .. }
    ) {
        anyhow::bail!("device '{id}' must be running to take a snapshot");
    }
    let sock = DeviceManager::control_socket_path(paths, id)?;
    let snap_dir = paths.device_snapshots_dir(id)?.join(snap_name);
    std::fs::create_dir_all(&snap_dir)?;
    #[cfg(not(unix))]
    {
        let _ = (sock, snap_dir, zstd);
        anyhow::bail!("live control-socket snapshot is not yet supported on Windows")
    }
    #[cfg(unix)]
    {
        let mut stream = UnixStream::connect(&sock)
            .with_context(|| format!("failed to connect to {}", sock.display()))?;
        if zstd {
            writeln!(stream, "save --zstd {}", snap_dir.display())?;
        } else {
            writeln!(stream, "save {}", snap_dir.display())?;
        }
        let mut reply = String::new();
        BufReader::new(stream).read_line(&mut reply)?;
        let reply = reply.trim().to_string();
        if !reply.starts_with("OK") {
            anyhow::bail!("snapshot failed: {reply}");
        }
        Ok(reply)
    }
}

pub fn run_doctor(paths: &ManagerPaths) -> DoctorReport {
    let mut checks = Vec::new();

    // 1. Hypervisor support
    #[cfg(target_os = "macos")]
    {
        let hvf_ok = Command::new("sysctl")
            .args(["-n", "kern.hv_support"])
            .output()
            .ok()
            .is_some_and(|o| String::from_utf8_lossy(&o.stdout).trim() == "1");
        checks.push(DoctorCheck {
            name: "Hypervisor.framework".into(),
            ok: hvf_ok,
            detail: if hvf_ok {
                "kern.hv_support = 1".into()
            } else {
                "kern.hv_support != 1".into()
            },
            fix_hint: "Requires macOS on x86_64 Intel with HVF enabled.".into(),
        });
    }
    #[cfg(target_os = "windows")]
    {
        use amulator_hv::Hypervisor;
        let whpx_ok = amulator_hv::WhpxHypervisor::new().is_supported();
        checks.push(DoctorCheck {
            name: "Windows Hypervisor Platform (WHPX)".into(),
            ok: whpx_ok,
            detail: if whpx_ok {
                "WinHvPlatform.dll loaded & hypervisor present".into()
            } else {
                "WHPX unavailable or disabled".into()
            },
            fix_hint: "Enable 'Windows Hypervisor Platform' in Turn Windows features on or off, then reboot.".into(),
        });
    }

    // 2. amulator binary + signing
    let bin = find_amulator_binary();
    #[cfg(target_os = "macos")]
    {
        let signed_ok = bin.as_ref().is_some_and(|p| {
            Command::new("codesign")
                .args(["-d", "--entitlements", ":-"])
                .arg(p)
                .output()
                .ok()
                .is_some_and(|o| {
                    String::from_utf8_lossy(&o.stdout).contains("com.apple.security.hypervisor")
                        || String::from_utf8_lossy(&o.stderr)
                            .contains("com.apple.security.hypervisor")
                })
        });
        checks.push(DoctorCheck {
            name: "Amulator Binary & Entitlements".into(),
            ok: bin.is_some() && signed_ok,
            detail: match (&bin, signed_ok) {
                (Some(p), true) => format!("{} (signed)", p.display()),
                (Some(p), false) => {
                    format!("{} (missing com.apple.security.hypervisor)", p.display())
                }
                (None, _) => "amulator binary not found".into(),
            },
            fix_hint: "Run: cargo build --release -p amulator-cli && codesign --entitlements entitlements.plist --force -s - target/release/amulator".into(),
        });
    }
    #[cfg(target_os = "windows")]
    checks.push(DoctorCheck {
        name: "Amulator Binary".into(),
        ok: bin.is_some(),
        detail: match &bin {
            Some(p) => p.display().to_string(),
            None => "amulator.exe not found".into(),
        },
        fix_hint: "Ensure amulator.exe is in the same folder as amulator-manager.exe.".into(),
    });

    // 3. VirGL / ANGLE libraries
    #[cfg(target_os = "windows")]
    {
        checks.push(DoctorCheck {
            name: "Display / Graphics".into(),
            ok: true,
            detail: "2D Software / SwiftShader (use --gpu 2d; VirGL D3D11 coming in next phase)"
                .into(),
            fix_hint: String::new(),
        });
    }
    #[cfg(target_os = "macos")]
    {
        let virgl_path = [
            "target/virglrenderer-dist/lib/libvirglrenderer.1.dylib",
            "target/virglrenderer-dist/lib/libvirglrenderer.dylib",
            "/opt/homebrew/lib/libvirglrenderer.dylib",
            "/usr/local/lib/libvirglrenderer.dylib",
            "/opt/homebrew/opt/virglrenderer/lib/libvirglrenderer.dylib",
            "/usr/local/opt/virglrenderer/lib/libvirglrenderer.dylib",
        ]
        .iter()
        .map(PathBuf::from)
        .find(|p| p.exists())
        .or_else(|| {
            bin.as_ref().and_then(|b| {
                let bin_dir = b.parent()?;
                [
                    bin_dir.join("../lib/libvirglrenderer.1.dylib"),
                    bin_dir.join("../lib/libvirglrenderer.dylib"),
                ]
                .into_iter()
                .find(|p| p.exists())
            })
        })
        .or_else(|| {
            bin.as_ref().and_then(|b| {
                let out = Command::new("otool").args(["-L"]).arg(b).output().ok()?;
                String::from_utf8_lossy(&out.stdout)
                    .lines()
                    .filter_map(|l| l.split_whitespace().next())
                    .find(|p| p.contains("libvirglrenderer"))
                    .map(PathBuf::from)
                    .filter(|p| p.exists())
            })
        });
        checks.push(DoctorCheck {
            name: "VirGL / ANGLE Metal".into(),
            ok: virgl_path.is_some(),
            detail: virgl_path
                .as_ref()
                .map(|p| p.display().to_string())
                .unwrap_or_else(|| "libvirglrenderer not found (3D VirGL unavailable)".into()),
            fix_hint: "Build virglrenderer/ANGLE or install virglrenderer via Homebrew.".into(),
        });
    }

    // 4. mke2fs (e2fsprogs) / built-in data disk formatter
    let mke2fs = find_mke2fs();
    checks.push(DoctorCheck {
        name: if cfg!(target_os = "windows") {
            "Data Disk Formatter".into()
        } else {
            "e2fsprogs (mke2fs)".into()
        },
        ok: if cfg!(target_os = "windows") {
            true
        } else {
            mke2fs.is_some()
        },
        detail: mke2fs
            .as_ref()
            .map(|p| p.display().to_string())
            .unwrap_or_else(|| {
                if cfg!(target_os = "windows") {
                    "built-in ext2 formatter (mke2fs.exe optional)".into()
                } else {
                    "mke2fs not found".into()
                }
            }),
        fix_hint: if cfg!(target_os = "windows") {
            String::new()
        } else {
            "Install with: brew install e2fsprogs".into()
        },
    });

    // 5. adb
    let adb = detect_adb_path();
    checks.push(DoctorCheck {
        name: "Android Debug Bridge (adb)".into(),
        ok: adb.is_some(),
        detail: adb.unwrap_or_else(|| "adb not found (optional)".into()),
        fix_hint: if cfg!(target_os = "windows") {
            "Install Android platform-tools (adb.exe) and add it to PATH.".into()
        } else {
            "Install Android platform-tools or brew install --cask android-platform-tools".into()
        },
    });

    // 6. Disk space
    let free_gb = free_space_gb(&paths.root);
    checks.push(DoctorCheck {
        name: "Storage Free Space".into(),
        ok: free_gb >= 10,
        detail: format!("{free_gb} GiB free at {}", paths.root.display()),
        fix_hint: "Free at least 10 GiB for Android images and device disks.".into(),
    });

    DoctorReport { checks }
}

#[cfg(windows)]
fn free_space_gb(path: &Path) -> u64 {
    use std::os::windows::ffi::OsStrExt;
    #[link(name = "kernel32")]
    extern "system" {
        fn GetDiskFreeSpaceExW(
            lp_directory_name: *const u16,
            lp_free_bytes_available_to_caller: *mut u64,
            lp_total_number_of_bytes: *mut u64,
            lp_total_number_of_free_bytes: *mut u64,
        ) -> i32;
    }
    let mut check_path = path.to_path_buf();
    while !check_path.exists() {
        let Some(parent) = check_path.parent() else {
            break;
        };
        check_path = parent.to_path_buf();
    }
    let wide: Vec<u16> = check_path
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    let mut avail: u64 = 0;
    // SAFETY: `wide` is NUL-terminated UTF-16 and `avail` is a valid stack `u64`.
    let ok = unsafe {
        GetDiskFreeSpaceExW(
            wide.as_ptr(),
            &raw mut avail,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        )
    };
    if ok == 0 {
        0
    } else {
        avail / (1024 * 1024 * 1024)
    }
}

#[cfg(unix)]
fn free_space_gb(path: &Path) -> u64 {
    let check_path = if path.exists() {
        path.to_path_buf()
    } else {
        path.parent().unwrap_or(Path::new("/")).to_path_buf()
    };
    let Ok(cstr) = std::ffi::CString::new(check_path.to_string_lossy().as_bytes()) else {
        return 0;
    };
    let mut stat: libc::statvfs = unsafe { std::mem::zeroed() };
    // SAFETY: `cstr` is a valid NUL-terminated path and `stat` is a valid `statvfs` struct.
    let rc = unsafe { libc::statvfs(cstr.as_ptr(), &mut stat) };
    if rc != 0 {
        return 0;
    }
    (stat.f_bavail as u64).saturating_mul(stat.f_frsize as u64) / (1024 * 1024 * 1024)
}

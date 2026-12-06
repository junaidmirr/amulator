use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::device::DeviceManager;
use crate::paths::ManagerPaths;
use crate::profile::ensure_initrd_profile_hook;
use crate::validate::{
    parse_ram_mb, validate_display_name, validate_extra_cmdline, validate_gpu_mode,
    validate_relative_subpath, validate_safe_id,
};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ImageConfig {
    pub id: String,
    pub name: String,
    pub android_version: String,
    pub arch: String,
    pub experimental: bool,
    pub min_ram: String,
    pub gpu_modes: Vec<String>,
    #[serde(default)]
    pub hwc: String,
    #[serde(default)]
    pub gralloc: String,
    #[serde(default)]
    pub no_suspend: bool,
    #[serde(default)]
    pub setupwizard: Option<u8>,
    #[serde(default)]
    pub extra_cmdline: String,
    #[serde(default)]
    pub iso_filename: String,
    #[serde(default)]
    pub kernel_filename: String,
    #[serde(default)]
    pub initrd_filename: String,
    #[serde(default)]
    pub system_filename: String,
    #[serde(default)]
    pub sha256: String,
    #[serde(default)]
    pub size_bytes: u64,
    #[serde(default)]
    pub source_url: String,
    #[serde(default)]
    pub warning: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedImageFiles {
    pub kernel: PathBuf,
    pub initrd: PathBuf,
    pub disk_ro: PathBuf,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KernelArch {
    X86_64,
    X86_32,
    Arm64,
    Arm32,
    AndroidBootImg,
    Unknown,
}

impl ImageConfig {
    /// Validates every field as untrusted input read from disk.
    pub fn validate(&self) -> Result<()> {
        validate_safe_id(&self.id)?;
        validate_display_name(&self.name)?;
        if self.arch != "x86_64" {
            anyhow::bail!(
                "unsupported architecture '{}' (only x86_64 is supported)",
                self.arch
            );
        }
        parse_ram_mb(&self.min_ram)?;
        if self.gpu_modes.is_empty() {
            anyhow::bail!("image '{}' must allow at least one GPU mode", self.id);
        }
        for m in &self.gpu_modes {
            validate_gpu_mode(m)?;
        }
        validate_extra_cmdline(&self.extra_cmdline)?;
        for f in [
            &self.iso_filename,
            &self.kernel_filename,
            &self.initrd_filename,
            &self.system_filename,
        ] {
            if !f.is_empty() {
                validate_relative_subpath(f)?;
            }
        }
        Ok(())
    }

    pub fn load(path: &Path) -> Result<Self> {
        let raw = std::fs::read_to_string(path)
            .with_context(|| format!("failed to read {}", path.display()))?;
        let cfg: ImageConfig =
            toml::from_str(&raw).with_context(|| format!("failed to parse {}", path.display()))?;
        cfg.validate()
            .with_context(|| format!("invalid image.toml at {}", path.display()))?;
        Ok(cfg)
    }

    pub fn save(&self, paths: &ManagerPaths) -> Result<()> {
        self.validate()?;
        let dir = paths.image_dir(&self.id)?;
        std::fs::create_dir_all(&dir)?;
        let raw = toml::to_string_pretty(self).context("serialize image.toml")?;
        std::fs::write(paths.image_toml(&self.id)?, raw)?;
        Ok(())
    }

    pub fn supports_gpu(&self, mode: &str) -> bool {
        self.gpu_modes.iter().any(|m| m == mode)
    }

    pub fn build_base_cmdline(&self, gpu_mode: &str) -> String {
        let mut parts = vec![
            "nokaslr".to_string(),
            "root=/dev/ram0".to_string(),
            "androidboot.selinux=permissive".to_string(),
            "SRC=/".to_string(),
            "DATA=/dev/vdb".to_string(),
        ];
        if !self.hwc.is_empty() {
            parts.push(format!("HWC={}", self.hwc));
        }
        if !self.gralloc.is_empty() {
            parts.push(format!("GRALLOC={}", self.gralloc));
        }
        if self.id == "android9" {
            let hwaccel = if gpu_mode == "software" { 0 } else { 1 };
            parts.push(format!("HWACCEL={hwaccel}"));
            parts.push("VIRT_WIFI=0".to_string());
        }
        if self.no_suspend {
            parts.push("NO_SUSPEND=1".to_string());
        }
        if let Some(sw) = self.setupwizard {
            parts.push(format!("SETUPWIZARD={sw}"));
        }
        if !self.extra_cmdline.trim().is_empty() {
            parts.push(self.extra_cmdline.trim().to_string());
        }
        parts.extend(["quiet", "mitigations=off", "tsc=reliable"].map(String::from));
        parts.join(" ")
    }
}

/// Inspects kernel header bytes without executing anything on the host.
pub fn detect_kernel_arch(buf: &[u8]) -> KernelArch {
    // Android boot.img magic: "ANDROID!" at 0x00
    if buf.len() >= 8 && &buf[0..8] == b"ANDROID!" {
        return KernelArch::AndroidBootImg;
    }
    // ARM64 Linux Image magic: "ARM\x64" at 0x38
    if buf.len() >= 0x3c && &buf[0x38..0x3c] == b"ARMd" {
        return KernelArch::Arm64;
    }
    // Linux x86 bzImage setup header: "HdrS" at 0x202, xloadflags at 0x236
    if buf.len() >= 0x238 && &buf[0x202..0x206] == b"HdrS" {
        let xloadflags = u16::from_le_bytes([buf[0x236], buf[0x237]]);
        if (xloadflags & 0x0001) != 0 {
            return KernelArch::X86_64;
        }
        return KernelArch::X86_32;
    }
    // ELF header
    if buf.len() >= 20 && &buf[0..4] == b"\x7fELF" {
        let e_machine = u16::from_le_bytes([buf[18], buf[19]]);
        return match e_machine {
            0x003e => KernelArch::X86_64,
            0x0003 => KernelArch::X86_32,
            0x00b7 => KernelArch::Arm64,
            0x0028 => KernelArch::Arm32,
            _ => KernelArch::Unknown,
        };
    }
    KernelArch::Unknown
}

pub fn sha256_file(
    path: &Path,
    cancel: &AtomicBool,
    mut on_progress: impl FnMut(u64, u64),
) -> Result<(String, u64)> {
    let total = std::fs::metadata(path)
        .with_context(|| format!("stat {}", path.display()))?
        .len();
    let mut f = File::open(path).with_context(|| format!("open {}", path.display()))?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 1024 * 1024];
    let mut done = 0u64;
    loop {
        if cancel.load(Ordering::Acquire) {
            anyhow::bail!("cancelled");
        }
        let n = f.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
        done += n as u64;
        on_progress(done, total);
    }
    let hex = format!("{:x}", hasher.finalize());
    Ok((hex, total))
}

pub struct ImageRegistry;

impl ImageRegistry {
    pub fn known_defaults() -> Vec<ImageConfig> {
        vec![
            ImageConfig {
                id: "android9".into(),
                name: "Android-x86 9.0-r2".into(),
                android_version: "9.0".into(),
                arch: "x86_64".into(),
                experimental: false,
                min_ram: "2G".into(),
                gpu_modes: vec!["virgl".into(), "software".into()],
                hwc: String::new(),
                gralloc: String::new(),
                no_suspend: false,
                setupwizard: None,
                extra_cmdline: String::new(),
                iso_filename: "android-x86_64-9.0-r2.iso".into(),
                kernel_filename: "kernel".into(),
                initrd_filename: "initrd.img".into(),
                system_filename: String::new(),
                sha256: "f7eb8fc56f29ad5432335dc054183acf086c539f3990f0b6e9ff58bd6df4604e".into(),
                size_bytes: 965_738_496,
                source_url: "https://sourceforge.net/projects/android-x86/files/Release%209.0/android-x86_64-9.0-r2.iso/download".into(),
                warning: String::new(),
            },
            ImageConfig {
                id: "bliss".into(),
                name: "BlissOS 16.9.7".into(),
                android_version: "13".into(),
                arch: "x86_64".into(),
                experimental: true,
                min_ram: "4G".into(),
                gpu_modes: vec!["virgl".into()],
                hwc: "drm_minigbm".into(),
                gralloc: "minigbm_arcvm".into(),
                no_suspend: true,
                setupwizard: Some(0),
                extra_cmdline: String::new(),
                iso_filename: "Bliss-v16.9.7-x86_64-OFFICIAL-foss-20241011.iso".into(),
                kernel_filename: "kernel".into(),
                initrd_filename: "initrd.img".into(),
                system_filename: String::new(),
                sha256: "735cb962ec6bd92b62eb82a812831a38d79a0dfdf12b7973d2d0f7ab001ba68e".into(),
                size_bytes: 2_342_518_784,
                source_url: "https://sourceforge.net/projects/blissos-x86/files/Official/BlissOS16/FOSS/Generic/Bliss-v16.9.7-x86_64-OFFICIAL-foss-20241011.iso/download".into(),
                warning: "Experimental: VirGL 3D only (~5 GiB host RSS). Software 2D is unsupported.".into(),
            },
        ]
    }

    pub fn seed_known(paths: &ManagerPaths) -> Result<()> {
        paths.ensure_base_dirs()?;
        for img in Self::known_defaults() {
            let toml_path = paths.image_toml(&img.id)?;
            if !toml_path.exists() {
                img.save(paths)?;
            }
        }
        Ok(())
    }

    pub fn list(paths: &ManagerPaths) -> Result<Vec<ImageConfig>> {
        Self::seed_known(paths)?;
        let mut out = Vec::new();
        for entry in std::fs::read_dir(paths.images_dir())? {
            let entry = entry?;
            let p = entry.path();
            if !p.is_dir() {
                continue;
            }
            let Some(name) = p.file_name().and_then(|s| s.to_str()) else {
                continue;
            };
            if validate_safe_id(name).is_err() {
                continue;
            }
            let toml_path = p.join("image.toml");
            if !toml_path.exists() {
                continue;
            }
            if let Ok(cfg) = ImageConfig::load(&toml_path) {
                if cfg.id == name {
                    out.push(cfg);
                }
            }
        }
        out.sort_by(|a, b| a.id.cmp(&b.id));
        Ok(out)
    }

    pub fn get(paths: &ManagerPaths, id: &str) -> Result<ImageConfig> {
        Self::seed_known(paths)?;
        let toml_path = paths.image_toml(id)?;
        let cfg = ImageConfig::load(&toml_path)?;
        if cfg.id != id {
            anyhow::bail!("image.toml id '{}' does not match '{id}'", cfg.id);
        }
        Ok(cfg)
    }

    pub fn resolve_files(paths: &ManagerPaths, img: &ImageConfig) -> Option<ResolvedImageFiles> {
        let img_dir = paths.image_dir(&img.id).ok()?;
        let k_name = if img.kernel_filename.is_empty() {
            "kernel"
        } else {
            &img.kernel_filename
        };
        let i_name = if img.initrd_filename.is_empty() {
            "initrd.img"
        } else {
            &img.initrd_filename
        };
        let d_name = if !img.iso_filename.is_empty() {
            &img.iso_filename
        } else {
            &img.system_filename
        };
        if d_name.is_empty() {
            return None;
        }
        for dir in Self::candidate_dirs_for(&img_dir, &img.id) {
            let k = dir.join(k_name);
            let i = dir.join(i_name);
            let d = dir.join(d_name);
            if k.exists() && i.exists() && d.exists() {
                return Some(ResolvedImageFiles {
                    kernel: k,
                    initrd: i,
                    disk_ro: d,
                });
            }
        }
        None
    }

    fn candidate_dirs_for(img_dir: &Path, id: &str) -> Vec<PathBuf> {
        let mut dirs = vec![img_dir.to_path_buf()];
        let home = std::env::var_os("HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("/tmp"));
        if id == "android9" {
            dirs.push(PathBuf::from("target/android"));
            dirs.push(home.join(".amulator/android"));
        } else if id == "bliss" {
            dirs.push(PathBuf::from("target/android-modern"));
            dirs.push(home.join(".amulator/android-modern"));
        }
        dirs
    }

    pub fn is_ready(paths: &ManagerPaths, img: &ImageConfig) -> bool {
        Self::resolve_files(paths, img).is_some()
    }

    /// Downloads and verifies a known image into `images/<id>/` (never bundled).
    pub fn download_known(
        paths: &ManagerPaths,
        id: &str,
        cancel: &AtomicBool,
        mut on_progress: impl FnMut(&str, u64, u64),
    ) -> Result<ImageConfig> {
        let mut img = Self::get(paths, id)?;
        if img.source_url.is_empty() || img.sha256.is_empty() {
            anyhow::bail!("image '{id}' has no download URL/checksum");
        }
        let dir = paths.image_dir(&img.id)?;
        std::fs::create_dir_all(&dir)?;
        let iso_path = dir.join(&img.iso_filename);

        if !iso_path.exists() {
            on_progress("Downloading ISO...", 0, img.size_bytes);
            let mut child = std::process::Command::new("curl")
                .args(["-fL", "-o"])
                .arg(&iso_path)
                .arg(&img.source_url)
                .spawn()
                .context("failed to spawn curl")?;
            loop {
                if cancel.load(Ordering::Acquire) {
                    let _ = child.kill();
                    let _ = child.wait();
                    let _ = std::fs::remove_file(&iso_path);
                    anyhow::bail!("download cancelled");
                }
                if let Some(st) = child.try_wait()? {
                    if !st.success() {
                        let _ = std::fs::remove_file(&iso_path);
                        anyhow::bail!("curl failed for {}", img.iso_filename);
                    }
                    break;
                }
                let cur = std::fs::metadata(&iso_path).map(|m| m.len()).unwrap_or(0);
                on_progress("Downloading ISO...", cur, img.size_bytes);
                std::thread::sleep(std::time::Duration::from_millis(250));
            }
        }

        let (actual, size) = sha256_file(&iso_path, cancel, |done, total| {
            on_progress("Verifying SHA-256...", done, total);
        })?;
        if actual != img.sha256 {
            let _ = std::fs::remove_file(&iso_path);
            anyhow::bail!("SHA-256 mismatch: got {actual}, expected {}", img.sha256);
        }
        img.size_bytes = size;

        if !dir.join("kernel").exists() || !dir.join("initrd.img").exists() {
            on_progress("Extracting kernel & initrd.img...", 0, 0);
            let status = std::process::Command::new("tar")
                .arg("-xf")
                .arg(&iso_path)
                .arg("-C")
                .arg(&dir)
                .args(["kernel", "initrd.img"])
                .status()
                .context("failed to run tar")?;
            if !status.success() {
                anyhow::bail!(
                    "failed to extract kernel and initrd.img from {}",
                    img.iso_filename
                );
            }
        }

        on_progress("Patching initrd profile hook...", 0, 0);
        ensure_initrd_profile_hook(&dir.join("initrd.img"))?;
        img.save(paths)?;
        Ok(img)
    }

    /// Imports an x86_64 ISO or folder (`kernel` + `initrd` + `system`/`iso`) as experimental.
    pub fn import_from_path(
        paths: &ManagerPaths,
        src_path: &Path,
        custom_name: Option<&str>,
        cancel: &AtomicBool,
        mut on_progress: impl FnMut(&str, u64, u64),
    ) -> Result<ImageConfig> {
        if !src_path.exists() {
            anyhow::bail!("source path does not exist: {}", src_path.display());
        }

        let raw_name = custom_name
            .map(str::to_string)
            .or_else(|| {
                src_path
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .map(str::to_string)
            })
            .unwrap_or_else(|| "custom-image".to_string());
        validate_display_name(&raw_name)?;
        let id = DeviceManager::slugify_id(&raw_name, &paths.images_dir());
        let dest_dir = paths.image_dir(&id)?;

        let (iso_filename, kernel_filename, initrd_filename, system_filename, hash_target, version) =
            if src_path.is_file() {
                let ext = src_path
                    .extension()
                    .and_then(|s| s.to_str())
                    .unwrap_or("")
                    .to_ascii_lowercase();
                if ext != "iso" {
                    anyhow::bail!(
                        "unsupported file type '.{ext}'; expected an x86_64 .iso or a folder with kernel + initrd + system image"
                    );
                }
                // Inspect ISO archive entries safely without executing anything.
                on_progress("Inspecting ISO layout...", 0, 0);
                let list_out = std::process::Command::new("tar")
                    .arg("-tf")
                    .arg(src_path)
                    .output()
                    .context("failed to list ISO contents with tar")?;
                if !list_out.status.success() {
                    anyhow::bail!("unrecognized ISO archive (could not read ISO9660 directory)");
                }
                let entries: Vec<&str> = std::str::from_utf8(&list_out.stdout)
                    .unwrap_or("")
                    .lines()
                    .collect();
                for e in &entries {
                    validate_relative_subpath(e)?;
                }
                let has_kernel = entries.iter().any(|e| *e == "kernel" || *e == "./kernel");
                let has_initrd = entries
                    .iter()
                    .any(|e| *e == "initrd.img" || *e == "./initrd.img");
                if !has_kernel || !has_initrd {
                    anyhow::bail!(
                        "ISO does not contain Android-x86 layout (missing top-level kernel and initrd.img)"
                    );
                }

                std::fs::create_dir_all(&dest_dir)?;
                let iso_name = src_path
                    .file_name()
                    .and_then(|s| s.to_str())
                    .unwrap_or("image.iso")
                    .to_string();
                validate_relative_subpath(&iso_name)?;
                let dest_iso = dest_dir.join(&iso_name);
                on_progress("Copying ISO...", 0, 0);
                std::fs::copy(src_path, &dest_iso)?;

                on_progress("Extracting kernel & initrd.img...", 0, 0);
                let st = std::process::Command::new("tar")
                    .arg("-xf")
                    .arg(&dest_iso)
                    .arg("-C")
                    .arg(&dest_dir)
                    .args(["kernel", "initrd.img"])
                    .status()?;
                if !st.success() {
                    let _ = std::fs::remove_dir_all(&dest_dir);
                    anyhow::bail!("failed to extract kernel/initrd.img from ISO");
                }
                let ver = guess_android_version(&iso_name);
                (
                    iso_name,
                    "kernel".to_string(),
                    "initrd.img".to_string(),
                    String::new(),
                    dest_iso,
                    ver,
                )
            } else {
                // Folder import: look for kernel + initrd + system/iso
                let kernel_src = src_path.join("kernel");
                let initrd_src = ["initrd.img", "ramdisk.img"]
                    .iter()
                    .map(|n| src_path.join(n))
                    .find(|p| p.exists())
                    .ok_or_else(|| anyhow::anyhow!("folder missing initrd.img or ramdisk.img"))?;
                if !kernel_src.exists() {
                    anyhow::bail!("folder missing kernel");
                }
                let sys_src = std::fs::read_dir(src_path)?
                    .filter_map(|e| e.ok().map(|e| e.path()))
                    .find(|p| {
                        p.is_file()
                            && p.file_name().and_then(|n| n.to_str()).is_some_and(|n| {
                                n.ends_with(".iso")
                                    || n == "system.img"
                                    || n == "system.sfs"
                                    || n == "system.efs"
                            })
                    })
                    .ok_or_else(|| {
                        anyhow::anyhow!(
                            "folder missing system image (.iso, system.img, or system.sfs)"
                        )
                    })?;

                std::fs::create_dir_all(&dest_dir)?;
                std::fs::copy(&kernel_src, dest_dir.join("kernel"))?;
                std::fs::copy(&initrd_src, dest_dir.join("initrd.img"))?;
                let sys_name = sys_src
                    .file_name()
                    .and_then(|s| s.to_str())
                    .unwrap_or("system.img")
                    .to_string();
                validate_relative_subpath(&sys_name)?;
                let dest_sys = dest_dir.join(&sys_name);
                on_progress("Copying system image...", 0, 0);
                std::fs::copy(&sys_src, &dest_sys)?;
                let ver = guess_android_version(&raw_name);
                (
                    String::new(),
                    "kernel".to_string(),
                    "initrd.img".to_string(),
                    sys_name,
                    dest_sys,
                    ver,
                )
            };

        // Check kernel architecture before finalizing import.
        let mut hdr = vec![0u8; 4096];
        let mut kf = File::open(dest_dir.join("kernel"))?;
        let n = kf.read(&mut hdr)?;
        hdr.truncate(n);
        match detect_kernel_arch(&hdr) {
            KernelArch::X86_64 => {}
            KernelArch::X86_32 => {
                let _ = std::fs::remove_dir_all(&dest_dir);
                anyhow::bail!("rejected: 32-bit x86 kernel detected (Amulator requires x86_64)");
            }
            KernelArch::Arm64 | KernelArch::Arm32 => {
                let _ = std::fs::remove_dir_all(&dest_dir);
                anyhow::bail!("rejected: ARM kernel detected (Amulator only emulates x86_64)");
            }
            KernelArch::AndroidBootImg => {
                let _ = std::fs::remove_dir_all(&dest_dir);
                anyhow::bail!("rejected: device-specific Android boot.img is not supported");
            }
            KernelArch::Unknown => {
                let _ = std::fs::remove_dir_all(&dest_dir);
                anyhow::bail!("rejected: unrecognized kernel format (expected x86_64 bzImage/ELF)");
            }
        }

        let (sha256, size_bytes) = sha256_file(&hash_target, cancel, |done, total| {
            on_progress("Computing SHA-256...", done, total);
        })?;
        let _ = ensure_initrd_profile_hook(&dest_dir.join("initrd.img"));

        let cfg = ImageConfig {
            id,
            name: raw_name,
            android_version: version,
            arch: "x86_64".into(),
            experimental: true,
            min_ram: "2G".into(),
            gpu_modes: vec!["virgl".into(), "software".into()],
            hwc: String::new(),
            gralloc: String::new(),
            no_suspend: false,
            setupwizard: Some(0),
            extra_cmdline: String::new(),
            iso_filename,
            kernel_filename,
            initrd_filename,
            system_filename,
            sha256,
            size_bytes,
            source_url: String::new(),
            warning: "Imported experimental x86_64 image.".into(),
        };
        cfg.save(paths)?;
        Ok(cfg)
    }

    pub fn delete(paths: &ManagerPaths, id: &str) -> Result<()> {
        if matches!(id, "android9" | "bliss") {
            let dir = paths.image_dir(id)?;
            for f in ["kernel", "initrd.img"] {
                let _ = std::fs::remove_file(dir.join(f));
            }
            if let Ok(img) = Self::get(paths, id) {
                if !img.iso_filename.is_empty() {
                    let _ = std::fs::remove_file(dir.join(&img.iso_filename));
                }
            }
            return Ok(());
        }
        let used_by = DeviceManager::list(paths)?
            .into_iter()
            .find(|d| d.image_id == id);
        if let Some(dev) = used_by {
            anyhow::bail!("image '{id}' is used by device '{}'", dev.name);
        }
        let dir = paths.image_dir(id)?;
        if !dir.exists() {
            anyhow::bail!("image '{id}' not found");
        }
        std::fs::remove_dir_all(&dir)?;
        Ok(())
    }
}

fn guess_android_version(name: &str) -> String {
    let lower = name.to_ascii_lowercase();
    if lower.contains("16.9") || lower.contains("android-13") || lower.contains("android13") {
        "13".into()
    } else if lower.contains("9.0") || lower.contains("android-9") {
        "9.0".into()
    } else if lower.contains("8.1") {
        "8.1".into()
    } else if lower.contains("11") {
        "11".into()
    } else if lower.contains("12") {
        "12".into()
    } else if lower.contains("14") {
        "14".into()
    } else {
        "Unknown (experimental)".into()
    }
}

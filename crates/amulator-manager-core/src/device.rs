use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use crate::paths::ManagerPaths;
use crate::profile::DeviceProfile;
use crate::validate::{
    parse_ram_mb, validate_cpus, validate_disk_size_mb, validate_display_name, validate_dpi,
    validate_extra_cmdline, validate_gpu_mode, validate_port_forward, validate_resolution,
    validate_safe_id,
};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct DeviceConfig {
    pub id: String,
    pub name: String,
    pub profile_id: String,
    pub image_id: String,
    pub resolution: String,
    pub dpi: u32,
    pub ram: String,
    pub cpus: u8,
    pub gpu_mode: String,
    pub data_disk_size_mb: u64,
    #[serde(default)]
    pub extra_cmdline: String,
    #[serde(default = "default_port_forwards")]
    pub port_forwards: Vec<String>,
    pub created_at: u64,
}

fn default_port_forwards() -> Vec<String> {
    vec!["tcp:5555-:5555".to_string()]
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DeviceStatus {
    Stopped,
    Booting { pid: u32 },
    Running { pid: u32 },
}

#[derive(Debug, Clone)]
pub struct CreateDeviceRequest {
    pub name: String,
    pub profile_id: String,
    pub image_id: String,
    pub resolution: Option<String>,
    pub dpi: Option<u32>,
    pub ram: Option<String>,
    pub cpus: Option<u8>,
    pub gpu_mode: String,
    pub data_disk_size_mb: u64,
    pub extra_cmdline: String,
    pub port_forwards: Vec<String>,
}

impl DeviceConfig {
    /// Validates every field as untrusted input read from disk.
    pub fn validate(&self) -> Result<()> {
        validate_safe_id(&self.id)?;
        validate_display_name(&self.name)?;
        validate_safe_id(&self.profile_id)?;
        validate_safe_id(&self.image_id)?;
        validate_resolution(&self.resolution)?;
        validate_dpi(self.dpi)?;
        parse_ram_mb(&self.ram)?;
        validate_cpus(self.cpus)?;
        validate_gpu_mode(&self.gpu_mode)?;
        validate_disk_size_mb(self.data_disk_size_mb)?;
        validate_extra_cmdline(&self.extra_cmdline)?;
        for fwd in &self.port_forwards {
            validate_port_forward(fwd)?;
        }
        Ok(())
    }

    pub fn load(path: &Path) -> Result<Self> {
        let raw = std::fs::read_to_string(path)
            .with_context(|| format!("failed to read {}", path.display()))?;
        let cfg: DeviceConfig =
            toml::from_str(&raw).with_context(|| format!("failed to parse {}", path.display()))?;
        cfg.validate()
            .with_context(|| format!("invalid device.toml at {}", path.display()))?;
        Ok(cfg)
    }

    pub fn save(&self, paths: &ManagerPaths) -> Result<()> {
        self.validate()?;
        let dir = paths.device_dir(&self.id)?;
        std::fs::create_dir_all(&dir)?;
        std::fs::create_dir_all(paths.device_snapshots_dir(&self.id)?)?;
        let raw = toml::to_string_pretty(self).context("serialize device.toml")?;
        std::fs::write(paths.device_toml(&self.id)?, raw)?;
        Ok(())
    }
}

pub struct DeviceManager;

impl DeviceManager {
    pub fn slugify_id(name: &str, existing_dir: &Path) -> String {
        let base: String = name
            .to_lowercase()
            .chars()
            .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
            .collect::<String>()
            .trim_matches('-')
            .chars()
            .take(32)
            .collect();
        let stem = if base.is_empty() { "device" } else { &base };
        if !existing_dir.join(stem).exists() {
            return stem.to_string();
        }
        for n in 2..1000u32 {
            let cand = format!("{stem}-{n}");
            if !existing_dir.join(&cand).exists() {
                return cand;
            }
        }
        let ts = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        format!("{stem}-{ts}")
    }

    pub fn create(
        paths: &ManagerPaths,
        profile: &DeviceProfile,
        req: CreateDeviceRequest,
    ) -> Result<DeviceConfig> {
        paths.ensure_base_dirs()?;
        let id = Self::slugify_id(&req.name, &paths.devices_dir());
        let ts = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        let cfg = DeviceConfig {
            id,
            name: req.name.trim().to_string(),
            profile_id: profile.id.clone(),
            image_id: req.image_id,
            resolution: req.resolution.unwrap_or_else(|| profile.resolution.clone()),
            dpi: req.dpi.unwrap_or(profile.dpi),
            ram: req.ram.unwrap_or_else(|| profile.default_ram.clone()),
            cpus: req.cpus.unwrap_or(profile.default_cpus),
            gpu_mode: req.gpu_mode,
            data_disk_size_mb: req.data_disk_size_mb,
            extra_cmdline: req.extra_cmdline,
            port_forwards: if req.port_forwards.is_empty() {
                default_port_forwards()
            } else {
                req.port_forwards
            },
            created_at: ts,
        };
        cfg.save(paths)?;
        Ok(cfg)
    }

    pub fn list(paths: &ManagerPaths) -> Result<Vec<DeviceConfig>> {
        let dir = paths.devices_dir();
        if !dir.exists() {
            return Ok(Vec::new());
        }
        let mut out = Vec::new();
        for entry in std::fs::read_dir(&dir)? {
            let entry = entry?;
            let path = entry.path();
            if !path.is_dir() {
                continue;
            }
            let Some(name) = path.file_name().and_then(|s| s.to_str()) else {
                continue;
            };
            if validate_safe_id(name).is_err() {
                continue;
            }
            let toml_path = path.join("device.toml");
            if !toml_path.exists() {
                continue;
            }
            if let Ok(cfg) = DeviceConfig::load(&toml_path) {
                if cfg.id == name {
                    out.push(cfg);
                }
            }
        }
        out.sort_by_key(|d| d.created_at);
        Ok(out)
    }

    pub fn get(paths: &ManagerPaths, id: &str) -> Result<DeviceConfig> {
        let toml_path = paths.device_toml(id)?;
        let cfg = DeviceConfig::load(&toml_path)?;
        if cfg.id != id {
            anyhow::bail!(
                "device.toml id '{}' does not match directory '{id}'",
                cfg.id
            );
        }
        Ok(cfg)
    }

    pub fn delete(paths: &ManagerPaths, id: &str) -> Result<()> {
        if !matches!(Self::status(paths, id), DeviceStatus::Stopped) {
            anyhow::bail!("stop device '{id}' before deleting");
        }
        let dir = paths.device_dir(id)?;
        if !dir.exists() {
            anyhow::bail!("device '{id}' not found");
        }
        std::fs::remove_dir_all(&dir)?;
        Ok(())
    }

    pub fn clone_device(
        paths: &ManagerPaths,
        src_id: &str,
        new_name: &str,
    ) -> Result<DeviceConfig> {
        if !matches!(Self::status(paths, src_id), DeviceStatus::Stopped) {
            anyhow::bail!("stop device '{src_id}' before cloning");
        }
        let src = Self::get(paths, src_id)?;
        validate_display_name(new_name)?;
        let new_id = Self::slugify_id(new_name, &paths.devices_dir());
        let ts = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        let mut cloned = src.clone();
        cloned.id = new_id.clone();
        cloned.name = new_name.trim().to_string();
        cloned.created_at = ts;
        cloned.save(paths)?;

        let src_disk = paths.device_data_disk(src_id)?;
        if src_disk.exists() {
            let dst_disk = paths.device_data_disk(&new_id)?;
            std::fs::copy(&src_disk, &dst_disk)?;
        }
        Ok(cloned)
    }

    pub fn list_snapshots(paths: &ManagerPaths, id: &str) -> Result<Vec<String>> {
        let snap_dir = paths.device_snapshots_dir(id)?;
        if !snap_dir.exists() {
            return Ok(Vec::new());
        }
        let mut snaps = Vec::new();
        for entry in std::fs::read_dir(&snap_dir)? {
            let entry = entry?;
            let p = entry.path();
            if p.is_dir() && p.join("state.amsnap").exists() {
                if let Some(n) = p.file_name().and_then(|s| s.to_str()) {
                    snaps.push(n.to_string());
                }
            }
        }
        snaps.sort();
        Ok(snaps)
    }

    pub fn control_socket_path(paths: &ManagerPaths, id: &str) -> Result<std::path::PathBuf> {
        Ok(paths.device_dir(id)?.join("control.sock"))
    }

    pub fn pid_file_path(paths: &ManagerPaths, id: &str) -> Result<std::path::PathBuf> {
        Ok(paths.device_dir(id)?.join("amulator.pid"))
    }

    pub fn log_file_path(paths: &ManagerPaths, id: &str) -> Result<std::path::PathBuf> {
        Ok(paths.device_dir(id)?.join("amulator.log"))
    }

    pub fn status(paths: &ManagerPaths, id: &str) -> DeviceStatus {
        let Ok(pid_path) = Self::pid_file_path(paths, id) else {
            return DeviceStatus::Stopped;
        };
        let Ok(raw) = std::fs::read_to_string(&pid_path) else {
            return DeviceStatus::Stopped;
        };
        let Ok(pid) = raw.trim().parse::<u32>() else {
            return DeviceStatus::Stopped;
        };
        if !is_pid_alive(pid) {
            let _ = std::fs::remove_file(&pid_path);
            return DeviceStatus::Stopped;
        }
        #[cfg(unix)]
        if let Ok(sock) = Self::control_socket_path(paths, id) {
            if std::os::unix::net::UnixStream::connect(&sock).is_ok() {
                return DeviceStatus::Running { pid };
            }
        }
        DeviceStatus::Booting { pid }
    }
}

pub fn is_pid_alive(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    #[cfg(unix)]
    {
        // SAFETY: `kill(pid, 0)` only probes process existence without sending a signal.
        unsafe { libc::kill(pid as libc::pid_t, 0) == 0 }
    }
    #[cfg(not(unix))]
    {
        false
    }
}

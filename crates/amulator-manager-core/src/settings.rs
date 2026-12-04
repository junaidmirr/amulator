use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use crate::paths::ManagerPaths;
use crate::validate::{parse_ram_mb, validate_cpus, validate_gpu_mode};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ManagerSettings {
    pub storage_root: String,
    pub adb_path: String,
    pub default_gpu: String,
    pub default_cpus: u8,
    pub default_ram: String,
    pub theme: String,
}

impl ManagerSettings {
    pub fn default_for(paths: &ManagerPaths) -> Self {
        Self {
            storage_root: paths.root.display().to_string(),
            adb_path: detect_adb_path().unwrap_or_default(),
            default_gpu: "virgl".to_string(),
            default_cpus: 4,
            default_ram: "4G".to_string(),
            theme: "system".to_string(),
        }
    }

    pub fn validate(&self) -> Result<()> {
        validate_gpu_mode(&self.default_gpu)?;
        validate_cpus(self.default_cpus)?;
        parse_ram_mb(&self.default_ram)?;
        if !matches!(self.theme.as_str(), "system" | "light" | "dark") {
            anyhow::bail!("invalid theme '{}'", self.theme);
        }
        if self.storage_root.trim().is_empty() || self.storage_root.contains('\0') {
            anyhow::bail!("invalid storage_root");
        }
        Ok(())
    }

    pub fn load_or_default(paths: &ManagerPaths) -> Self {
        let path = paths.manager_toml();
        let Ok(raw) = std::fs::read_to_string(&path) else {
            return Self::default_for(paths);
        };
        let Ok(s) = toml::from_str::<ManagerSettings>(&raw) else {
            return Self::default_for(paths);
        };
        if s.validate().is_ok() {
            s
        } else {
            Self::default_for(paths)
        }
    }

    pub fn save(&self, paths: &ManagerPaths) -> Result<()> {
        self.validate()?;
        paths.ensure_base_dirs()?;
        let raw = toml::to_string_pretty(self).context("serialize manager.toml")?;
        std::fs::write(paths.manager_toml(), raw).context("write manager.toml")
    }
}

pub fn detect_adb_path() -> Option<String> {
    if let Ok(out) = std::process::Command::new("which").arg("adb").output() {
        if out.status.success() {
            let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
            if !s.is_empty() {
                return Some(s);
            }
        }
    }
    let home = std::env::var_os("HOME").map(std::path::PathBuf::from)?;
    let sdk_adb = home.join("Library/Android/sdk/platform-tools/adb");
    if sdk_adb.exists() {
        return Some(sdk_adb.display().to_string());
    }
    None
}

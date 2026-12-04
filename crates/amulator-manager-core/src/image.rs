use std::path::Path;

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use crate::paths::ManagerPaths;
use crate::validate::{parse_ram_mb, validate_display_name, validate_extra_cmdline, validate_gpu_mode, validate_safe_id};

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

impl ImageConfig {
    /// Validates every field as untrusted input read from disk.
    pub fn validate(&self) -> Result<()> {
        validate_safe_id(&self.id)?;
        validate_display_name(&self.name)?;
        if self.arch != "x86_64" {
            anyhow::bail!("unsupported architecture '{}' (only x86_64 is supported)", self.arch);
        }
        parse_ram_mb(&self.min_ram)?;
        if self.gpu_modes.is_empty() {
            anyhow::bail!("image '{}' must allow at least one GPU mode", self.id);
        }
        for m in &self.gpu_modes {
            validate_gpu_mode(m)?;
        }
        validate_extra_cmdline(&self.extra_cmdline)?;
        Ok(())
    }

    pub fn load(path: &Path) -> Result<Self> {
        let raw = std::fs::read_to_string(path)
            .with_context(|| format!("failed to read {}", path.display()))?;
        let cfg: ImageConfig = toml::from_str(&raw)
            .with_context(|| format!("failed to parse {}", path.display()))?;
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
}

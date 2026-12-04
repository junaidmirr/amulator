use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use crate::paths::ManagerPaths;
use crate::validate::{
    parse_ram_mb, validate_cpus, validate_display_name, validate_dpi, validate_prop_value,
    validate_resolution, validate_safe_id,
};

const BUNDLED_PROFILES_TOML: &str = include_str!("../profiles.toml");

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct DeviceProfile {
    pub id: String,
    pub brand: String,
    pub model: String,
    pub resolution: String,
    pub dpi: u32,
    pub default_ram: String,
    pub default_cpus: u8,
    pub manufacturer: String,
    pub device: String,
    pub name: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProfileCatalog {
    pub profiles: Vec<DeviceProfile>,
}

impl DeviceProfile {
    /// Validates every field as untrusted input read from disk.
    pub fn validate(&self) -> Result<()> {
        validate_safe_id(&self.id)?;
        validate_display_name(&self.model)?;
        validate_resolution(&self.resolution)?;
        validate_dpi(self.dpi)?;
        parse_ram_mb(&self.default_ram)?;
        validate_cpus(self.default_cpus)?;
        validate_prop_value(&self.brand)?;
        validate_prop_value(&self.model)?;
        validate_prop_value(&self.manufacturer)?;
        validate_prop_value(&self.device)?;
        validate_prop_value(&self.name)?;
        Ok(())
    }
}

impl ProfileCatalog {
    pub fn parse_and_validate(raw: &str) -> Result<Self> {
        let catalog: ProfileCatalog =
            toml::from_str(raw).context("failed to parse profiles.toml")?;
        if catalog.profiles.is_empty() {
            anyhow::bail!("profiles.toml must contain at least one profile");
        }
        for p in &catalog.profiles {
            p.validate()
                .with_context(|| format!("invalid profile '{}'", p.id))?;
        }
        Ok(catalog)
    }

    pub fn load_or_seed(paths: &ManagerPaths) -> Result<Self> {
        paths.ensure_base_dirs()?;
        let path = paths.profiles_toml();
        if !path.exists() {
            std::fs::write(&path, BUNDLED_PROFILES_TOML)
                .with_context(|| format!("failed to write {}", path.display()))?;
        }
        let raw = std::fs::read_to_string(&path)
            .with_context(|| format!("failed to read {}", path.display()))?;
        Self::parse_and_validate(&raw)
    }

    pub fn find(&self, id: &str) -> Option<&DeviceProfile> {
        self.profiles.iter().find(|p| p.id == id)
    }
}

use std::path::{Path, PathBuf};

use crate::validate::{validate_safe_id, Result};

/// Canonical storage layout under `~/Library/Application Support/Amulator/` (or a custom root).
#[derive(Debug, Clone)]
pub struct ManagerPaths {
    pub root: PathBuf,
}

impl ManagerPaths {
    pub fn default_macos() -> Self {
        #[cfg(target_os = "windows")]
        {
            let base = std::env::var_os("LOCALAPPDATA")
                .map(PathBuf::from)
                .or_else(|| {
                    std::env::var_os("USERPROFILE").map(|p| PathBuf::from(p).join("AppData\\Local"))
                })
                .unwrap_or_else(std::env::temp_dir);
            return Self {
                root: base.join("Amulator"),
            };
        }
        #[cfg(not(target_os = "windows"))]
        {
            let home = std::env::var_os("HOME")
                .map(PathBuf::from)
                .unwrap_or_else(std::env::temp_dir);
            Self {
                root: home.join("Library/Application Support/Amulator"),
            }
        }
    }

    pub fn with_root(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    pub fn ensure_base_dirs(&self) -> std::io::Result<()> {
        std::fs::create_dir_all(self.devices_dir())?;
        std::fs::create_dir_all(self.images_dir())?;
        Ok(())
    }

    pub fn devices_dir(&self) -> PathBuf {
        self.root.join("devices")
    }

    pub fn device_dir(&self, id: &str) -> Result<PathBuf> {
        validate_safe_id(id)?;
        Ok(self.devices_dir().join(id))
    }

    pub fn device_toml(&self, id: &str) -> Result<PathBuf> {
        Ok(self.device_dir(id)?.join("device.toml"))
    }

    pub fn device_data_disk(&self, id: &str) -> Result<PathBuf> {
        Ok(self.device_dir(id)?.join("data.img"))
    }

    pub fn device_snapshots_dir(&self, id: &str) -> Result<PathBuf> {
        Ok(self.device_dir(id)?.join("snapshots"))
    }

    pub fn images_dir(&self) -> PathBuf {
        self.root.join("images")
    }

    pub fn image_dir(&self, id: &str) -> Result<PathBuf> {
        validate_safe_id(id)?;
        Ok(self.images_dir().join(id))
    }

    pub fn image_toml(&self, id: &str) -> Result<PathBuf> {
        Ok(self.image_dir(id)?.join("image.toml"))
    }

    pub fn profiles_toml(&self) -> PathBuf {
        self.root.join("profiles.toml")
    }

    pub fn manager_toml(&self) -> PathBuf {
        self.root.join("manager.toml")
    }

    pub fn root(&self) -> &Path {
        &self.root
    }
}

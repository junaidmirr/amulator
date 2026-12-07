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

pub fn encode_cmdline_prop(s: &str) -> String {
    s.trim().replace(' ', "__")
}

pub fn profile_cmdline_args(profile: &DeviceProfile, resolution: &str, dpi: u32) -> String {
    format!(
        "video={resolution} AMULATOR_MFR={} AMULATOR_BRAND={} AMULATOR_MODEL={} AMULATOR_DEVICE={} AMULATOR_NAME={} AMULATOR_DPI={dpi}",
        encode_cmdline_prop(&profile.manufacturer),
        encode_cmdline_prop(&profile.brand),
        encode_cmdline_prop(&profile.model),
        encode_cmdline_prop(&profile.device),
        encode_cmdline_prop(&profile.name),
    )
}

/// Idempotently patches an Android-x86/BlissOS `initrd.img` to apply `AMULATOR_*` profile
/// properties into `default.prop` and `/system/build.prop` before `switch_root`.
#[cfg(not(unix))]
pub fn ensure_initrd_profile_hook(_initrd_path: &std::path::Path) -> Result<()> {
    Ok(())
}

#[cfg(unix)]
pub fn ensure_initrd_profile_hook(initrd_path: &std::path::Path) -> Result<()> {
    let check = std::process::Command::new("bash")
        .arg("-c")
        .arg(format!(
            "gzip -dc {:?} | grep -q 'AMULATOR_MODEL'",
            initrd_path
        ))
        .status()
        .context("failed to inspect initrd.img")?;
    if check.success() {
        return Ok(());
    }

    let tmp_dir = std::env::temp_dir().join(format!(
        "amulator-initrd-{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos()
    ));
    std::fs::create_dir_all(&tmp_dir)?;
    let initrd_abs = std::fs::canonicalize(initrd_path)?;

    let unpack = std::process::Command::new("bash")
        .arg("-c")
        .arg(format!(
            "gzip -dc {:?} | (cd {:?} && cpio -idmu --quiet)",
            initrd_abs, tmp_dir
        ))
        .status()
        .context("failed to unpack initrd.img")?;
    if !unpack.success() {
        let _ = std::fs::remove_dir_all(&tmp_dir);
        anyhow::bail!("failed to unpack {}", initrd_path.display());
    }

    let init_path = tmp_dir.join("init");
    let src = std::fs::read_to_string(&init_path)
        .with_context(|| format!("failed to read {}", init_path.display()))?;
    let target = "exec ${SWITCH:-switch_root} /android /init";
    if !src.contains(target) {
        let _ = std::fs::remove_dir_all(&tmp_dir);
        anyhow::bail!("switch_root marker not found in initrd /init");
    }

    let hook = r#"
# Amulator: apply device profile properties before switch_root
if [ -n "$AMULATOR_MODEL" ]; then
    _am_dec() { echo "$1" | sed 's/__/ /g'; }
    {
        [ -n "$AMULATOR_MFR" ] && echo "ro.product.manufacturer=$(_am_dec "$AMULATOR_MFR")"
        [ -n "$AMULATOR_BRAND" ] && echo "ro.product.brand=$(_am_dec "$AMULATOR_BRAND")"
        echo "ro.product.model=$(_am_dec "$AMULATOR_MODEL")"
        [ -n "$AMULATOR_DEVICE" ] && echo "ro.product.device=$(_am_dec "$AMULATOR_DEVICE")"
        [ -n "$AMULATOR_NAME" ] && echo "ro.product.name=$(_am_dec "$AMULATOR_NAME")"
        [ -n "$AMULATOR_DPI" ] && echo "ro.sf.lcd_density=$AMULATOR_DPI"
    } >> default.prop
    if [ -f /android/system/build.prop ]; then
        grep -vE '^(ro\.product\.(manufacturer|brand|model|device|name)|ro\.sf\.lcd_density)=' /android/system/build.prop > /tmp/amulator_build.prop
        {
            [ -n "$AMULATOR_MFR" ] && echo "ro.product.manufacturer=$(_am_dec "$AMULATOR_MFR")"
            [ -n "$AMULATOR_BRAND" ] && echo "ro.product.brand=$(_am_dec "$AMULATOR_BRAND")"
            echo "ro.product.model=$(_am_dec "$AMULATOR_MODEL")"
            [ -n "$AMULATOR_DEVICE" ] && echo "ro.product.device=$(_am_dec "$AMULATOR_DEVICE")"
            [ -n "$AMULATOR_NAME" ] && echo "ro.product.name=$(_am_dec "$AMULATOR_NAME")"
            [ -n "$AMULATOR_DPI" ] && echo "ro.sf.lcd_density=$AMULATOR_DPI"
        } >> /tmp/amulator_build.prop
        mount --bind /tmp/amulator_build.prop /android/system/build.prop
    fi
fi
"#;
    let patched = src.replacen(target, &format!("{hook}\n{target}"), 1);
    std::fs::write(&init_path, patched)?;

    let tmp_out = initrd_abs.with_extension("img.tmp");
    let repack = std::process::Command::new("bash")
        .arg("-c")
        .arg(format!(
            "(cd {:?} && find . | cpio -o -H newc --quiet | gzip -1 > {:?})",
            tmp_dir, tmp_out
        ))
        .status()
        .context("failed to repack initrd.img")?;
    let _ = std::fs::remove_dir_all(&tmp_dir);
    if !repack.success() {
        let _ = std::fs::remove_file(&tmp_out);
        anyhow::bail!("failed to repack {}", initrd_path.display());
    }
    std::fs::rename(&tmp_out, &initrd_abs)?;
    Ok(())
}

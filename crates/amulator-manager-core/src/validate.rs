use thiserror::Error;

#[derive(Debug, Error)]
pub enum ValidationError {
    #[error(
        "invalid identifier '{0}': must be 1..=64 ASCII [a-zA-Z0-9_-] chars without traversal"
    )]
    InvalidId(String),
    #[error("invalid name '{0}'")]
    InvalidName(String),
    #[error("invalid resolution '{0}' (expected WxH in 240..=4096)")]
    InvalidResolution(String),
    #[error("invalid DPI {0} (expected 120..=640)")]
    InvalidDpi(u32),
    #[error("invalid RAM '{0}' (expected e.g. 512M, 2G..=64G)")]
    InvalidRam(String),
    #[error("invalid CPU count {0} (expected 1..=16)")]
    InvalidCpus(u8),
    #[error("invalid GPU mode '{0}' (expected virgl or software)")]
    InvalidGpuMode(String),
    #[error("invalid disk size {0} MiB (expected 512..=524288)")]
    InvalidDiskSize(u64),
    #[error("invalid property value '{0}'")]
    InvalidProperty(String),
    #[error("invalid port forward '{0}' (expected tcp:<host>-:<guest>)")]
    InvalidPortForward(String),
    #[error("unsafe extra_cmdline token '{0}'")]
    InvalidCmdline(String),
    #[error("unsafe path '{0}'")]
    UnsafePath(String),
}

pub type Result<T> = std::result::Result<T, ValidationError>;

pub fn validate_safe_id(id: &str) -> Result<()> {
    if id.is_empty()
        || id.len() > 64
        || id.starts_with('.')
        || id.contains("..")
        || id.contains('/')
        || id.contains('\\')
        || !id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    {
        return Err(ValidationError::InvalidId(id.to_string()));
    }
    Ok(())
}

pub fn validate_display_name(name: &str) -> Result<()> {
    let t = name.trim();
    if t.is_empty() || t.len() > 80 || t.chars().any(|c| c.is_control()) {
        return Err(ValidationError::InvalidName(name.to_string()));
    }
    Ok(())
}

pub fn validate_resolution(res: &str) -> Result<(u32, u32)> {
    let Some((w_s, h_s)) = res.split_once('x') else {
        return Err(ValidationError::InvalidResolution(res.to_string()));
    };
    let Ok(w) = w_s.parse::<u32>() else {
        return Err(ValidationError::InvalidResolution(res.to_string()));
    };
    let Ok(h) = h_s.parse::<u32>() else {
        return Err(ValidationError::InvalidResolution(res.to_string()));
    };
    if !(240..=4096).contains(&w) || !(240..=4096).contains(&h) {
        return Err(ValidationError::InvalidResolution(res.to_string()));
    }
    Ok((w, h))
}

pub fn validate_dpi(dpi: u32) -> Result<()> {
    if !(120..=640).contains(&dpi) {
        return Err(ValidationError::InvalidDpi(dpi));
    }
    Ok(())
}

pub fn parse_ram_mb(ram: &str) -> Result<u64> {
    let s = ram.trim();
    let mb = if let Some(g) = s.strip_suffix('G').or_else(|| s.strip_suffix('g')) {
        g.parse::<u64>()
            .ok()
            .and_then(|v| v.checked_mul(1024))
            .ok_or_else(|| ValidationError::InvalidRam(ram.to_string()))?
    } else if let Some(m) = s.strip_suffix('M').or_else(|| s.strip_suffix('m')) {
        m.parse::<u64>()
            .map_err(|_| ValidationError::InvalidRam(ram.to_string()))?
    } else {
        return Err(ValidationError::InvalidRam(ram.to_string()));
    };
    if !(512..=65536).contains(&mb) {
        return Err(ValidationError::InvalidRam(ram.to_string()));
    }
    Ok(mb)
}

pub fn validate_cpus(cpus: u8) -> Result<()> {
    if !(1..=16).contains(&cpus) {
        return Err(ValidationError::InvalidCpus(cpus));
    }
    Ok(())
}

pub fn validate_gpu_mode(gpu: &str) -> Result<()> {
    if !matches!(gpu, "virgl" | "software") {
        return Err(ValidationError::InvalidGpuMode(gpu.to_string()));
    }
    Ok(())
}

pub fn validate_disk_size_mb(mb: u64) -> Result<()> {
    if !(512..=524_288).contains(&mb) {
        return Err(ValidationError::InvalidDiskSize(mb));
    }
    Ok(())
}

pub fn validate_prop_value(val: &str) -> Result<()> {
    if val.is_empty()
        || val.len() > 64
        || val
            .chars()
            .any(|c| c.is_control() || matches!(c, '\'' | '"' | ';' | '&' | '|' | '$' | '`' | '\\'))
    {
        return Err(ValidationError::InvalidProperty(val.to_string()));
    }
    Ok(())
}

pub fn validate_port_forward(fwd: &str) -> Result<()> {
    let Some(rest) = fwd.strip_prefix("tcp:") else {
        return Err(ValidationError::InvalidPortForward(fwd.to_string()));
    };
    let Some((host_s, guest_s)) = rest.split_once("-:") else {
        return Err(ValidationError::InvalidPortForward(fwd.to_string()));
    };
    let Ok(host_p) = host_s.parse::<u16>() else {
        return Err(ValidationError::InvalidPortForward(fwd.to_string()));
    };
    let Ok(guest_p) = guest_s.parse::<u16>() else {
        return Err(ValidationError::InvalidPortForward(fwd.to_string()));
    };
    if host_p == 0 || guest_p == 0 {
        return Err(ValidationError::InvalidPortForward(fwd.to_string()));
    }
    Ok(())
}

pub fn validate_extra_cmdline(cmdline: &str) -> Result<()> {
    if cmdline.len() > 1024 || cmdline.chars().any(|c| c.is_control()) {
        return Err(ValidationError::InvalidCmdline(cmdline.to_string()));
    }
    for tok in cmdline.split_whitespace() {
        if tok.contains([';', '&', '|', '$', '`']) {
            return Err(ValidationError::InvalidCmdline(tok.to_string()));
        }
    }
    Ok(())
}

/// Ensures an archive entry or relative path cannot escape `base_dir` via `..` or absolute paths.
pub fn validate_relative_subpath(rel: &str) -> Result<()> {
    if rel.is_empty() || rel.starts_with('/') || rel.starts_with('\\') || rel.contains('\0') {
        return Err(ValidationError::UnsafePath(rel.to_string()));
    }
    for comp in std::path::Path::new(rel).components() {
        match comp {
            std::path::Component::Normal(_) | std::path::Component::CurDir => {}
            _ => return Err(ValidationError::UnsafePath(rel.to_string())),
        }
    }
    Ok(())
}

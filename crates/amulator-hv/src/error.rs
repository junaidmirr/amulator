use thiserror::Error;

/// Errors returned by the hypervisor backend.
#[derive(Debug, Error, Clone, Copy, PartialEq, Eq)]
pub enum HvError {
    #[error("general hypervisor error (HV_ERROR)")]
    Error,
    #[error("hypervisor resource busy (HV_BUSY)")]
    Busy,
    #[error("invalid argument (HV_BAD_ARGUMENT)")]
    BadArgument,
    #[error("out of hypervisor resources (HV_NO_RESOURCES)")]
    NoResources,
    #[error("no hypervisor device available (HV_NO_DEVICE)")]
    NoDevice,
    #[error("permission denied: missing com.apple.security.hypervisor entitlement? (HV_DENIED)")]
    Denied,
    #[error("hypervisor memory fault (HV_FAULT)")]
    Fault,
    #[error("operation unsupported on this host (HV_UNSUPPORTED)")]
    Unsupported,
    #[error("unknown hypervisor error code: {0:#x}")]
    Unknown(i32),
}

pub type Result<T> = std::result::Result<T, HvError>;

// HVF mach_error_t codes from <Hypervisor/hv_error.h>
const HV_SUCCESS: i32 = 0;
const HV_ERROR: i32 = 0xfae9_4001_u32 as i32;
const HV_BUSY: i32 = 0xfae9_4002_u32 as i32;
const HV_BAD_ARGUMENT: i32 = 0xfae9_4003_u32 as i32;
const HV_NO_RESOURCES: i32 = 0xfae9_4005_u32 as i32;
const HV_NO_DEVICE: i32 = 0xfae9_4006_u32 as i32;
const HV_DENIED: i32 = 0xfae9_4007_u32 as i32;
const HV_FAULT: i32 = 0xfae9_4008_u32 as i32;
const HV_UNSUPPORTED: i32 = 0xfae9_400f_u32 as i32;

impl HvError {
    /// Convert a raw HVF `hv_return_t` status code into `Result<()>`.
    pub fn check_hvf(code: i32) -> Result<()> {
        match code {
            HV_SUCCESS => Ok(()),
            HV_ERROR => Err(Self::Error),
            HV_BUSY => Err(Self::Busy),
            HV_BAD_ARGUMENT => Err(Self::BadArgument),
            HV_NO_RESOURCES => Err(Self::NoResources),
            HV_NO_DEVICE => Err(Self::NoDevice),
            HV_DENIED => Err(Self::Denied),
            HV_FAULT => Err(Self::Fault),
            HV_UNSUPPORTED => Err(Self::Unsupported),
            other => Err(Self::Unknown(other)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hvf_error_codes_map_cleanly() {
        assert_eq!(HvError::check_hvf(0), Ok(()));
        assert_eq!(HvError::check_hvf(HV_ERROR), Err(HvError::Error));
        assert_eq!(HvError::check_hvf(HV_BUSY), Err(HvError::Busy));
        assert_eq!(
            HvError::check_hvf(HV_BAD_ARGUMENT),
            Err(HvError::BadArgument)
        );
        assert_eq!(
            HvError::check_hvf(HV_NO_RESOURCES),
            Err(HvError::NoResources)
        );
        assert_eq!(HvError::check_hvf(HV_NO_DEVICE), Err(HvError::NoDevice));
        assert_eq!(HvError::check_hvf(HV_DENIED), Err(HvError::Denied));
        assert_eq!(HvError::check_hvf(HV_FAULT), Err(HvError::Fault));
        assert_eq!(
            HvError::check_hvf(HV_UNSUPPORTED),
            Err(HvError::Unsupported)
        );
        assert_eq!(HvError::check_hvf(12345), Err(HvError::Unknown(12345)));
    }
}

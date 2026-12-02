use amulator_devices::snapshot::SnapshotError;
use amulator_hv::HvError;
use thiserror::Error;

/// Errors returned by the VMM core.
#[derive(Debug, Error)]
pub enum VmmError {
    #[error("hypervisor error: {0}")]
    Hv(#[from] HvError),

    #[error("memory allocation failed: {0}")]
    Alloc(#[from] std::io::Error),

    #[error(
        "guest memory access out of bounds: addr={addr:#x}, len={len}, ram_size={ram_size:#x}"
    )]
    OutOfBounds {
        addr: u64,
        len: usize,
        ram_size: usize,
    },

    #[error("invalid memory size: {0}")]
    InvalidSize(usize),

    #[error("invalid kernel image: {0}")]
    InvalidKernel(&'static str),

    #[error("unmapped guest physical memory access at {0:#x}")]
    UnmappedGpa(u64),

    #[error("snapshot error: {0}")]
    Snapshot(#[from] SnapshotError),
}

pub type Result<T> = std::result::Result<T, VmmError>;

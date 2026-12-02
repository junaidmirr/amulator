//! Intel 82801AA AC97 PCI audio controller and CoreAudio (`cpal`) host backend.

pub mod ac97;
pub mod host;
pub mod ring;

pub use ac97::{
    Ac97Pci, AC97_DEFAULT_NABM_BASE, AC97_DEFAULT_NAM_BASE, AC97_NABM_BAR_SIZE, AC97_NAM_BAR_SIZE,
};
pub use host::{AudioStats, HostAudio};

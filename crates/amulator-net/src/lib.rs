//! Safe network backend abstraction (`NetBackend`) and `libslirp` NAT/DHCP/DNS backend.

#[cfg(unix)]
pub mod slirp;

#[cfg(not(unix))]
pub mod slirp {
    use crate::{NetBackend, NetError, PortForward, Result};

    pub struct SlirpBackend;

    impl SlirpBackend {
        pub fn new(_forwards: &[PortForward]) -> Result<Self> {
            Err(NetError::SlirpInit)
        }

        pub fn set_rx_waker(&mut self, _waker: std::sync::Arc<dyn Fn() + Send + Sync>) {}
    }

    impl NetBackend for SlirpBackend {
        fn send_frame(&mut self, _frame: &[u8]) -> std::io::Result<()> {
            Ok(())
        }
        fn recv_frame(&mut self) -> Option<Vec<u8>> {
            None
        }
        fn set_rx_waker(&mut self, _waker: std::sync::Arc<dyn Fn() + Send + Sync>) {}
    }
}

use std::collections::VecDeque;
use std::sync::Arc;

use thiserror::Error;

pub use slirp::SlirpBackend;

#[derive(Debug, Error)]
pub enum NetError {
    #[error("invalid port forward '{0}' (expected tcp:<host>-:<guest> or udp:<host>-:<guest>)")]
    InvalidForward(String),
    #[error("failed to initialize libslirp")]
    SlirpInit,
    #[error("failed to add host forward {0}:{1}")]
    HostForward(u16, u16),
    #[error("network I/O error: {0}")]
    Io(#[from] std::io::Error),
}

pub type Result<T> = std::result::Result<T, NetError>;

/// Host-to-guest port forwarding rule (e.g. `tcp:5555-:5555`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PortForward {
    pub is_udp: bool,
    pub host_port: u16,
    pub guest_port: u16,
}

impl PortForward {
    /// Parses `<tcp|udp>:<host_port>-:<guest_port>` (also accepts `<tcp|udp>:<host_port>:<guest_port>`).
    pub fn parse(spec: &str) -> Result<Self> {
        let (proto, rest) = spec
            .split_once(':')
            .ok_or_else(|| NetError::InvalidForward(spec.to_string()))?;
        let is_udp = match proto {
            "tcp" => false,
            "udp" => true,
            _ => return Err(NetError::InvalidForward(spec.to_string())),
        };
        let (host_str, guest_str) = rest
            .split_once("-:")
            .or_else(|| rest.split_once(':'))
            .ok_or_else(|| NetError::InvalidForward(spec.to_string()))?;
        let host_port: u16 = host_str
            .parse()
            .map_err(|_| NetError::InvalidForward(spec.to_string()))?;
        let guest_port: u16 = guest_str
            .parse()
            .map_err(|_| NetError::InvalidForward(spec.to_string()))?;
        if host_port == 0 || guest_port == 0 {
            return Err(NetError::InvalidForward(spec.to_string()));
        }
        Ok(Self {
            is_udp,
            host_port,
            guest_port,
        })
    }
}

/// Pluggable Ethernet frame backend for `virtio-net`.
pub trait NetBackend: Send {
    /// Sends an Ethernet frame (without virtio-net header) from the guest to the host network.
    fn send_frame(&mut self, frame: &[u8]) -> std::io::Result<()>;

    /// Pops the next Ethernet frame destined for the guest, if any.
    fn recv_frame(&mut self) -> Option<Vec<u8>>;

    /// Registers a wake callback invoked whenever new RX frames arrive for the guest.
    fn set_rx_waker(&mut self, waker: Arc<dyn Fn() + Send + Sync>);

    /// Tears down active host sockets/connections and rebinds port forwards (used on snapshot restore).
    fn reset_connections(&mut self) {}
}

const MAX_LOOPBACK_PACKETS: usize = 64;

/// Simple in-memory loopback backend for unit tests.
#[derive(Default)]
pub struct LoopbackBackend {
    queue: VecDeque<Vec<u8>>,
    waker: Option<Arc<dyn Fn() + Send + Sync>>,
}

impl LoopbackBackend {
    pub fn new() -> Self {
        Self::default()
    }
}

impl NetBackend for LoopbackBackend {
    fn send_frame(&mut self, frame: &[u8]) -> std::io::Result<()> {
        if !frame.is_empty() && self.queue.len() < MAX_LOOPBACK_PACKETS {
            self.queue.push_back(frame.to_vec());
            if let Some(ref w) = self.waker {
                w();
            }
        }
        Ok(())
    }

    fn recv_frame(&mut self) -> Option<Vec<u8>> {
        self.queue.pop_front()
    }

    fn set_rx_waker(&mut self, waker: Arc<dyn Fn() + Send + Sync>) {
        self.waker = Some(waker);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_port_forwards() {
        assert_eq!(
            PortForward::parse("tcp:5555-:5555").unwrap(),
            PortForward {
                is_udp: false,
                host_port: 5555,
                guest_port: 5555
            }
        );
        assert_eq!(
            PortForward::parse("udp:5353-:53").unwrap(),
            PortForward {
                is_udp: true,
                host_port: 5353,
                guest_port: 53
            }
        );
        assert!(PortForward::parse("icmp:80-:80").is_err());
        assert!(PortForward::parse("tcp:0-:80").is_err());
        assert!(PortForward::parse("bad").is_err());
    }
}

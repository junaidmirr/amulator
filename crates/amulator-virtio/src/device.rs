use amulator_devices::snapshot::{Result as SnapResult, SnapshotReader, SnapshotWriter};

use crate::queue::VirtQueue;

/// VirtIO device interface decoupled from the transport (MMIO or PCI).
pub trait VirtioDevice: Send {
    /// VirtIO device ID (1 = net, 2 = blk, 4 = rng).
    fn device_type(&self) -> u32;

    /// Device feature bits (bits 0..63). Transport adds `VIRTIO_F_VERSION_1` if needed.
    fn features(&self) -> u64;

    /// Called when the driver writes negotiated features.
    fn ack_features(&mut self, _features: u64) {}

    /// Maximum queue size for each virtqueue supported by this device.
    fn queue_max_sizes(&self) -> &[u16];

    /// Reads device-specific configuration space starting at `offset`.
    fn read_config(&self, offset: u64, data: &mut [u8]);

    /// Writes device-specific configuration space starting at `offset`.
    fn write_config(&mut self, _offset: u64, _data: &[u8]) {}

    /// Handles a guest kick on `queue_idx`. Returns `true` if a used-buffer IRQ should be raised.
    fn queue_notify(&mut self, queue_idx: usize, queues: &mut [VirtQueue]) -> bool;

    /// Polls for asynchronous completions (e.g. worker-thread disk I/O).
    /// Returns `true` if a used-buffer IRQ should be raised.
    fn poll(&mut self, _queues: &mut [VirtQueue]) -> bool {
        false
    }

    /// Polls for a device configuration change interrupt.
    fn poll_config_irq(&mut self) -> bool {
        false
    }

    /// Resets device state to power-on defaults.
    fn reset(&mut self) {}

    /// Prepares the device for snapshotting (e.g. flushes pending disk I/O or rejects unsupported modes).
    fn prepare_snapshot(&mut self, _queues: &mut [VirtQueue]) -> SnapResult<()> {
        Ok(())
    }

    /// Serializes device-specific state.
    fn save_device_state(&self, _w: &mut SnapshotWriter) -> SnapResult<()> {
        Ok(())
    }

    /// Restores device-specific state.
    fn restore_device_state(
        &mut self,
        _r: &mut SnapshotReader<'_>,
        _version: u32,
    ) -> SnapResult<()> {
        Ok(())
    }

    /// Hook called after restore completes (e.g. re-present display or reset slirp connections).
    fn on_post_restore(&mut self) {}
}

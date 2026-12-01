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

    /// Resets device state to power-on defaults.
    fn reset(&mut self) {}
}

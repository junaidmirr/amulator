//! Lock-free single-producer / single-consumer ring buffer for `i16` PCM samples.
//!
//! Used between the AC97 DMA worker thread and the real-time CoreAudio (`cpal`) callback
//! so neither side ever locks or blocks a vCPU thread.

use std::cell::UnsafeCell;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

/// Lock-free SPSC ring buffer of `i16` samples (capacity must be a power of two).
pub struct SampleRing {
    buf: Box<[UnsafeCell<i16>]>,
    mask: usize,
    head: AtomicUsize,
    tail: AtomicUsize,
    underruns: AtomicU64,
    overruns: AtomicU64,
}

// SAFETY: Single producer updates `head` and writes only `[head .. tail + cap)`,
// single consumer updates `tail` and reads only `[tail .. head)` with Acquire/Release ordering.
unsafe impl Send for SampleRing {}
// SAFETY: Concurrent access is restricted to one producer thread (`push_slice`) and one
// consumer thread (`pop_slice`), synchronized via `Acquire`/`Release` atomic indices.
unsafe impl Sync for SampleRing {}

impl SampleRing {
    /// Creates a ring buffer with `capacity_pow2` samples (rounded up to next power of two, min 64).
    pub fn new(capacity_pow2: usize) -> Self {
        let cap = capacity_pow2.max(64).next_power_of_two();
        let buf: Vec<UnsafeCell<i16>> = (0..cap).map(|_| UnsafeCell::new(0)).collect();
        Self {
            buf: buf.into_boxed_slice(),
            mask: cap - 1,
            head: AtomicUsize::new(0),
            tail: AtomicUsize::new(0),
            underruns: AtomicU64::new(0),
            overruns: AtomicU64::new(0),
        }
    }

    pub fn capacity(&self) -> usize {
        self.buf.len()
    }

    pub fn len(&self) -> usize {
        let h = self.head.load(Ordering::Acquire);
        let t = self.tail.load(Ordering::Acquire);
        h.wrapping_sub(t)
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn free(&self) -> usize {
        self.capacity() - self.len()
    }

    pub fn underruns(&self) -> u64 {
        self.underruns.load(Ordering::Relaxed)
    }

    pub fn overruns(&self) -> u64 {
        self.overruns.load(Ordering::Relaxed)
    }

    /// Producer: pushes as many samples from `src` as fit; drops excess and increments `overruns`.
    pub fn push_slice(&self, src: &[i16]) -> usize {
        let cap = self.buf.len();
        let h = self.head.load(Ordering::Relaxed);
        let t = self.tail.load(Ordering::Acquire);
        let avail = cap - h.wrapping_sub(t);
        let n = src.len().min(avail);
        if n < src.len() {
            self.overruns.fetch_add(1, Ordering::Relaxed);
        }
        for (i, &sample) in src[..n].iter().enumerate() {
            let idx = (h.wrapping_add(i)) & self.mask;
            // SAFETY: `idx` is in `0..cap`, exclusively owned by the producer until `head` advances.
            unsafe {
                *self.buf[idx].get() = sample;
            }
        }
        self.head.store(h.wrapping_add(n), Ordering::Release);
        n
    }

    /// Consumer: pops up to `dst.len()` samples; fills any shortfall with `0` (silence)
    /// and increments `underruns`. Returns the number of real samples popped.
    pub fn pop_slice(&self, dst: &mut [i16]) -> usize {
        let h = self.head.load(Ordering::Acquire);
        let t = self.tail.load(Ordering::Relaxed);
        let avail = h.wrapping_sub(t);
        let n = dst.len().min(avail);
        for (i, slot) in dst[..n].iter_mut().enumerate() {
            let idx = (t.wrapping_add(i)) & self.mask;
            // SAFETY: `idx` is in `0..cap`, written before `head` Release and not overwritten until `tail` advances.
            *slot = unsafe { *self.buf[idx].get() };
        }
        if n < dst.len() {
            dst[n..].fill(0);
            self.underruns.fetch_add(1, Ordering::Relaxed);
        }
        self.tail.store(t.wrapping_add(n), Ordering::Release);
        n
    }

    /// Resets indices (used when audio stream is stopped/reset or snapshot-restored).
    pub fn clear(&self) {
        let h = self.head.load(Ordering::Acquire);
        self.tail.store(h, Ordering::Release);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ring_push_pop_wraparound_and_counters() {
        let ring = SampleRing::new(64);
        assert_eq!(ring.capacity(), 64);
        assert_eq!(ring.len(), 0);
        assert_eq!(ring.free(), 64);

        let data: Vec<i16> = (0..40).collect();
        assert_eq!(ring.push_slice(&data), 40);
        assert_eq!(ring.len(), 40);

        let mut out = [0i16; 30];
        assert_eq!(ring.pop_slice(&mut out), 30);
        assert_eq!(&out, &(0..30).collect::<Vec<_>>()[..]);

        // Wraparound push of 50 (only 54 free).
        let more: Vec<i16> = (100..150).collect();
        assert_eq!(ring.push_slice(&more), 50);
        assert_eq!(ring.overruns(), 0);

        // Overrun: push 10 when only 4 free.
        assert_eq!(ring.push_slice(&[7; 10]), 4);
        assert_eq!(ring.overruns(), 1);

        // Drain all 64 and trigger underrun.
        let mut big = [123i16; 80];
        assert_eq!(ring.pop_slice(&mut big), 64);
        assert_eq!(ring.underruns(), 1);
        assert!(big[64..].iter().all(|&s| s == 0));
    }
}

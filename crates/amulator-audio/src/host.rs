//! Host CoreAudio (`cpal`) playback and opt-in microphone capture backend.
//!
//! Converts between the guest's fixed 48 kHz stereo `i16` ring buffers and the host
//! CoreAudio stream format (`f32` / `i16`, any device sample rate). Falls back to a
//! host-clock-paced null sink if no audio device is present (e.g. CI).

use std::sync::atomic::{AtomicBool, AtomicU16, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{SampleFormat, Stream, StreamConfig};

use crate::ring::SampleRing;

pub const GUEST_SAMPLE_RATE: u32 = 48_000;
pub const GUEST_CHANNELS: usize = 2;
/// Ring buffer capacity in `i16` samples (~170 ms at 48 kHz stereo = 8192 * 2 = 16384).
pub const RING_CAPACITY_SAMPLES: usize = 16_384;

/// Shared lock-free audio state and counters between AC97 DMA and the host audio callback.
pub struct HostAudio {
    pub playback_ring: SampleRing,
    pub capture_ring: SampleRing,
    pub playback_active: AtomicBool,
    pub capture_active: AtomicBool,
    pub muted: AtomicBool,
    pub playback_samples: AtomicU64,
    pub playback_peak_abs: AtomicU16,
    pub capture_samples: AtomicU64,
    pub host_clock_paced: AtomicBool,
    out_stream: Mutex<Option<Stream>>,
    in_stream: Mutex<Option<Stream>>,
}

/// Snapshot of audio counters for `--stats` and tests.
#[derive(Debug, Clone, Copy, Default)]
pub struct AudioStats {
    pub playback_samples: u64,
    pub playback_underruns: u64,
    pub playback_overruns: u64,
    pub playback_peak_abs: u16,
    pub capture_samples: u64,
    pub capture_underruns: u64,
    pub capture_overruns: u64,
}

impl HostAudio {
    /// Creates a silent/null `HostAudio` backend without opening CoreAudio (for unit tests).
    pub fn open_null() -> Arc<Self> {
        Arc::new(Self {
            playback_ring: SampleRing::new(RING_CAPACITY_SAMPLES),
            capture_ring: SampleRing::new(RING_CAPACITY_SAMPLES),
            playback_active: AtomicBool::new(false),
            capture_active: AtomicBool::new(false),
            muted: AtomicBool::new(false),
            playback_samples: AtomicU64::new(0),
            playback_peak_abs: AtomicU16::new(0),
            capture_samples: AtomicU64::new(0),
            host_clock_paced: AtomicBool::new(false),
            out_stream: Mutex::new(None),
            in_stream: Mutex::new(None),
        })
    }

    /// Opens CoreAudio playback (and capture if `enable_mic` is true).
    /// Never fails VM startup: logs a warning and falls back to silence/null pacing on error.
    pub fn open(enable_mic: bool) -> Arc<Self> {
        let host = cpal::default_host();
        let shared = Arc::new(Self {
            playback_ring: SampleRing::new(RING_CAPACITY_SAMPLES),
            capture_ring: SampleRing::new(RING_CAPACITY_SAMPLES),
            playback_active: AtomicBool::new(false),
            capture_active: AtomicBool::new(false),
            muted: AtomicBool::new(false),
            playback_samples: AtomicU64::new(0),
            playback_peak_abs: AtomicU16::new(0),
            capture_samples: AtomicU64::new(0),
            host_clock_paced: AtomicBool::new(false),
            out_stream: Mutex::new(None),
            in_stream: Mutex::new(None),
        });

        let out_stream = Self::try_open_output(&host, &shared);
        let in_stream = if enable_mic {
            Self::try_open_input(&host, &shared)
        } else {
            None
        };

        shared
            .host_clock_paced
            .store(out_stream.is_some(), Ordering::Relaxed);
        *shared.out_stream.lock().unwrap() = out_stream;
        *shared.in_stream.lock().unwrap() = in_stream;
        shared
    }

    pub fn set_output_playing(&self, playing: bool) {
        if let Some(ref s) = *self.out_stream.lock().unwrap() {
            if playing {
                let _ = s.play();
            } else {
                let _ = s.pause();
            }
        }
    }

    pub fn stats(&self) -> AudioStats {
        AudioStats {
            playback_samples: self.playback_samples.load(Ordering::Relaxed),
            playback_underruns: self.playback_ring.underruns(),
            playback_overruns: self.playback_ring.overruns(),
            playback_peak_abs: self.playback_peak_abs.load(Ordering::Relaxed),
            capture_samples: self.capture_samples.load(Ordering::Relaxed),
            capture_underruns: self.capture_ring.underruns(),
            capture_overruns: self.capture_ring.overruns(),
        }
    }

    fn try_open_output(host: &cpal::Host, shared: &Arc<Self>) -> Option<Stream> {
        let dev = match host.default_output_device() {
            Some(d) => d,
            None => {
                tracing::warn!("no host audio output device; falling back to paced null sink");
                return None;
            }
        };
        let supported = match dev.default_output_config() {
            Ok(c) => c,
            Err(e) => {
                tracing::warn!("default_output_config failed: {e}; using null audio sink");
                return None;
            }
        };
        let sample_format = supported.sample_format();
        let mut cfg: StreamConfig = supported.into();
        // Prefer 48 kHz stereo when supported, otherwise resample from 48 kHz in callback.
        let dev_rate = cfg.sample_rate;
        let dev_channels = usize::from(cfg.channels).max(1);
        let shared_c = shared.clone();

        let err_fn = |err: cpal::Error| {
            tracing::warn!("CoreAudio output stream error: {err}");
        };

        let stream_res = match sample_format {
            SampleFormat::F32 => dev.build_output_stream(
                cfg,
                move |data: &mut [f32], _| {
                    Self::fill_output_f32(&shared_c, data, dev_rate, dev_channels);
                },
                err_fn,
                None,
            ),
            SampleFormat::I16 => dev.build_output_stream(
                cfg,
                move |data: &mut [i16], _| {
                    Self::fill_output_i16(&shared_c, data, dev_rate, dev_channels);
                },
                err_fn,
                None,
            ),
            other => {
                // Retry explicitly with F32 if device supports it.
                cfg.sample_rate = GUEST_SAMPLE_RATE;
                cfg.channels = GUEST_CHANNELS as u16;
                tracing::debug!("unexpected output sample format {other:?}, requesting F32");
                dev.build_output_stream(
                    cfg,
                    move |data: &mut [f32], _| {
                        Self::fill_output_f32(&shared_c, data, GUEST_SAMPLE_RATE, GUEST_CHANNELS);
                    },
                    err_fn,
                    None,
                )
            }
        };

        match stream_res {
            Ok(s) => {
                // Start paused so idle VMs incur zero CoreAudio callback CPU until guest plays audio.
                let _ = s.pause();
                tracing::info!(
                    rate = dev_rate,
                    channels = dev_channels,
                    "CoreAudio playback stream ready (paused until playback)"
                );
                Some(s)
            }
            Err(e) => {
                tracing::warn!("failed to build audio output stream: {e}");
                None
            }
        }
    }

    fn try_open_input(host: &cpal::Host, shared: &Arc<Self>) -> Option<Stream> {
        let dev = match host.default_input_device() {
            Some(d) => d,
            None => {
                tracing::warn!("--mic requested but no input device found; feeding silence");
                return None;
            }
        };
        let supported = match dev.default_input_config() {
            Ok(c) => c,
            Err(e) => {
                tracing::warn!(
                    "microphone permission denied or unavailable ({e}); feeding silence"
                );
                return None;
            }
        };
        let sample_format = supported.sample_format();
        let cfg: StreamConfig = supported.into();
        let dev_rate = cfg.sample_rate;
        let dev_channels = usize::from(cfg.channels).max(1);
        let shared_c = shared.clone();

        let err_fn = |err: cpal::Error| {
            tracing::warn!("CoreAudio input stream error: {err}");
        };

        let stream_res = match sample_format {
            SampleFormat::F32 => dev.build_input_stream(
                cfg,
                move |data: &[f32], _| {
                    Self::drain_input_f32(&shared_c, data, dev_rate, dev_channels);
                },
                err_fn,
                None,
            ),
            SampleFormat::I16 => dev.build_input_stream(
                cfg,
                move |data: &[i16], _| {
                    Self::drain_input_i16(&shared_c, data, dev_rate, dev_channels);
                },
                err_fn,
                None,
            ),
            other => {
                tracing::warn!("unsupported mic sample format {other:?}; feeding silence");
                return None;
            }
        };

        match stream_res {
            Ok(s) => {
                if let Err(e) = s.play() {
                    tracing::warn!("failed to start mic input stream: {e}");
                    return None;
                }
                tracing::info!(
                    rate = dev_rate,
                    channels = dev_channels,
                    "CoreAudio microphone capture started"
                );
                Some(s)
            }
            Err(e) => {
                tracing::warn!("microphone capture denied/failed ({e}); feeding silence");
                None
            }
        }
    }

    fn pop_resampled_stereo(shared: &HostAudio, out_frames: usize, dev_rate: u32, dst: &mut [i16]) {
        if shared.playback_ring.is_empty() && !shared.playback_active.load(Ordering::Relaxed) {
            dst[..out_frames * GUEST_CHANNELS].fill(0);
            return;
        }
        if dev_rate == GUEST_SAMPLE_RATE {
            let n = shared
                .playback_ring
                .pop_slice(&mut dst[..out_frames * GUEST_CHANNELS]);
            Self::record_playback_metrics(shared, &dst[..n]);
            return;
        }
        // Simple nearest/linear resampling from 48 kHz to `dev_rate`.
        let src_frames = ((out_frames as u64 * u64::from(GUEST_SAMPLE_RATE))
            .div_ceil(u64::from(dev_rate.max(1)))) as usize;
        let need_samples = (src_frames * GUEST_CHANNELS).min(RING_CAPACITY_SAMPLES);
        let mut tmp = vec![0i16; need_samples];
        let popped = shared.playback_ring.pop_slice(&mut tmp);
        Self::record_playback_metrics(shared, &tmp[..popped]);
        let avail_src_frames = tmp.len() / GUEST_CHANNELS;
        for f in 0..out_frames {
            let sf = ((f * avail_src_frames) / out_frames.max(1))
                .min(avail_src_frames.saturating_sub(1));
            dst[f * 2] = tmp[sf * 2];
            dst[f * 2 + 1] = tmp[sf * 2 + 1];
        }
    }

    fn record_playback_metrics(shared: &HostAudio, samples: &[i16]) {
        if samples.is_empty() {
            return;
        }
        shared
            .playback_samples
            .fetch_add(samples.len() as u64, Ordering::Relaxed);
        let mut peak = 0u16;
        for &s in samples {
            let a = s.unsigned_abs();
            if a > peak {
                peak = a;
            }
        }
        let mut cur = shared.playback_peak_abs.load(Ordering::Relaxed);
        while peak > cur {
            match shared.playback_peak_abs.compare_exchange_weak(
                cur,
                peak,
                Ordering::Relaxed,
                Ordering::Relaxed,
            ) {
                Ok(_) => break,
                Err(actual) => cur = actual,
            }
        }
    }

    pub fn toggle_mute(&self) -> bool {
        !self.muted.fetch_xor(true, Ordering::Relaxed)
    }

    fn fill_output_f32(shared: &HostAudio, data: &mut [f32], dev_rate: u32, dev_channels: usize) {
        let frames = data.len() / dev_channels.max(1);
        let mut stereo = vec![0i16; frames * GUEST_CHANNELS];
        Self::pop_resampled_stereo(shared, frames, dev_rate, &mut stereo);
        if shared.muted.load(Ordering::Relaxed) {
            data.fill(0.0);
            return;
        }
        for (f, frame) in data.chunks_exact_mut(dev_channels).enumerate() {
            let l = f32::from(stereo[f * 2]) / 32768.0;
            let r = f32::from(stereo[f * 2 + 1]) / 32768.0;
            if dev_channels == 1 {
                frame[0] = (l + r) * 0.5;
            } else {
                frame[0] = l;
                frame[1] = r;
                for extra in &mut frame[2..] {
                    *extra = 0.0;
                }
            }
        }
    }

    fn fill_output_i16(shared: &HostAudio, data: &mut [i16], dev_rate: u32, dev_channels: usize) {
        let frames = data.len() / dev_channels.max(1);
        let mut stereo = vec![0i16; frames * GUEST_CHANNELS];
        Self::pop_resampled_stereo(shared, frames, dev_rate, &mut stereo);
        if shared.muted.load(Ordering::Relaxed) {
            data.fill(0);
            return;
        }
        for (f, frame) in data.chunks_exact_mut(dev_channels).enumerate() {
            let l = stereo[f * 2];
            let r = stereo[f * 2 + 1];
            if dev_channels == 1 {
                frame[0] = ((i32::from(l) + i32::from(r)) / 2) as i16;
            } else {
                frame[0] = l;
                frame[1] = r;
                for extra in &mut frame[2..] {
                    *extra = 0;
                }
            }
        }
    }

    fn push_resampled_capture(
        shared: &HostAudio,
        in_frames: usize,
        dev_rate: u32,
        stereo_src: &[i16],
    ) {
        if !shared.capture_active.load(Ordering::Relaxed) || in_frames == 0 {
            return;
        }
        if dev_rate == GUEST_SAMPLE_RATE {
            let pushed = shared.capture_ring.push_slice(stereo_src);
            shared
                .capture_samples
                .fetch_add(pushed as u64, Ordering::Relaxed);
            return;
        }
        let out_frames = ((in_frames as u64 * u64::from(GUEST_SAMPLE_RATE))
            / u64::from(dev_rate.max(1))) as usize;
        let mut out = vec![0i16; out_frames * GUEST_CHANNELS];
        for f in 0..out_frames {
            let sf = ((f * in_frames) / out_frames.max(1)).min(in_frames - 1);
            out[f * 2] = stereo_src[sf * 2];
            out[f * 2 + 1] = stereo_src[sf * 2 + 1];
        }
        let pushed = shared.capture_ring.push_slice(&out);
        shared
            .capture_samples
            .fetch_add(pushed as u64, Ordering::Relaxed);
    }

    fn drain_input_f32(shared: &HostAudio, data: &[f32], dev_rate: u32, dev_channels: usize) {
        if !shared.capture_active.load(Ordering::Relaxed) {
            return;
        }
        let frames = data.len() / dev_channels.max(1);
        let mut stereo = Vec::with_capacity(frames * GUEST_CHANNELS);
        for frame in data.chunks_exact(dev_channels) {
            let l = (frame[0].clamp(-1.0, 1.0) * 32767.0) as i16;
            let r = if dev_channels > 1 {
                (frame[1].clamp(-1.0, 1.0) * 32767.0) as i16
            } else {
                l
            };
            stereo.push(l);
            stereo.push(r);
        }
        Self::push_resampled_capture(shared, frames, dev_rate, &stereo);
    }

    fn drain_input_i16(shared: &HostAudio, data: &[i16], dev_rate: u32, dev_channels: usize) {
        if !shared.capture_active.load(Ordering::Relaxed) {
            return;
        }
        let frames = data.len() / dev_channels.max(1);
        let mut stereo = Vec::with_capacity(frames * GUEST_CHANNELS);
        for frame in data.chunks_exact(dev_channels) {
            let l = frame[0];
            let r = if dev_channels > 1 { frame[1] } else { l };
            stereo.push(l);
            stereo.push(r);
        }
        Self::push_resampled_capture(shared, frames, dev_rate, &stereo);
    }
}

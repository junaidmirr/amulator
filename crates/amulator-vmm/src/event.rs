#[cfg(unix)]
use std::os::fd::RawFd;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::Duration;

use amulator_hv::VcpuInterruptHandle;
use tracing::warn;

const USER_WAKE_IDENT: usize = 2;
const LAPIC_TIMER_BASE_IDENT: usize = 100;
const PIT_TIMER_IDENT: usize = 200;

struct VcpuSlot {
    pending: Mutex<bool>,
    cvar: Condvar,
    handle: Mutex<Option<Arc<dyn VcpuInterruptHandle>>>,
}

impl VcpuSlot {
    fn new() -> Self {
        Self {
            pending: Mutex::new(false),
            cvar: Condvar::new(),
            handle: Mutex::new(None),
        }
    }

    fn wake(&self) {
        {
            let mut p = self.pending.lock().unwrap();
            *p = true;
            self.cvar.notify_one();
        }
        if let Some(ref h) = *self.handle.lock().unwrap() {
            h.interrupt();
        }
    }

    fn wait(&self) {
        let guard = self.pending.lock().unwrap();
        let mut guard = self.cvar.wait_while(guard, |p| !*p).unwrap();
        *guard = false;
    }
}

/// Coordinates per-vCPU `HLT` sleeps and `hv_vcpu_interrupt` kicks without polling.
pub struct VcpuWakeGate {
    slots: Vec<VcpuSlot>,
}

impl Default for VcpuWakeGate {
    fn default() -> Self {
        Self::new(1)
    }
}

impl VcpuWakeGate {
    pub fn new(num_cpus: u8) -> Self {
        let count = usize::from(num_cpus.max(1));
        let slots = (0..count).map(|_| VcpuSlot::new()).collect();
        Self { slots }
    }

    pub fn register_vcpu(&self, vcpu_id: u8, handle: Arc<dyn VcpuInterruptHandle>) {
        if let Some(slot) = self.slots.get(usize::from(vcpu_id)) {
            *slot.handle.lock().unwrap() = Some(handle);
        }
    }

    /// Wakes a specific vCPU from `HLT` sleep or kicks it out of `hv_vcpu_run`.
    pub fn wake_vcpu(&self, vcpu_id: u8) {
        if let Some(slot) = self.slots.get(usize::from(vcpu_id)) {
            slot.wake();
        }
    }

    /// Wakes all vCPUs (used for broadcast device IRQs and shutdown).
    pub fn wake(&self) {
        for slot in &self.slots {
            slot.wake();
        }
    }

    /// Blocks `vcpu_id` until `wake_vcpu(vcpu_id)` or `wake()` is called.
    pub fn wait_vcpu(&self, vcpu_id: u8) {
        if let Some(slot) = self.slots.get(usize::from(vcpu_id)) {
            slot.wait();
        }
    }
}

/// `kqueue`-backed event loop driving exact-deadline LAPIC/PIT timers and async wakeups.
#[cfg(unix)]
pub struct EventLoop {
    kq: RawFd,
    gate: Arc<VcpuWakeGate>,
    stop: Arc<AtomicBool>,
    done: Arc<(Mutex<bool>, Condvar)>,
    thread: Option<thread::JoinHandle<()>>,
}

#[cfg(unix)]
impl EventLoop {
    pub fn start(gate: Arc<VcpuWakeGate>) -> std::io::Result<Self> {
        // SAFETY: `kqueue()` takes no arguments and returns a new fd or -1.
        let kq = unsafe { libc::kqueue() };
        if kq < 0 {
            return Err(std::io::Error::last_os_error());
        }

        let changes = [libc::kevent {
            ident: USER_WAKE_IDENT,
            filter: libc::EVFILT_USER,
            flags: libc::EV_ADD | libc::EV_CLEAR,
            fflags: 0,
            data: 0,
            udata: std::ptr::null_mut(),
        }];
        // SAFETY: registering user wake event on our valid `kq` fd.
        let rc = unsafe {
            libc::kevent(
                kq,
                changes.as_ptr(),
                changes.len() as i32,
                std::ptr::null_mut(),
                0,
                std::ptr::null(),
            )
        };
        if rc < 0 {
            let err = std::io::Error::last_os_error();
            // SAFETY: closing `kq` on error.
            unsafe { libc::close(kq) };
            return Err(err);
        }

        let stop = Arc::new(AtomicBool::new(false));
        let stop_clone = stop.clone();
        let done = Arc::new((Mutex::new(false), Condvar::new()));
        let done_clone = done.clone();
        let gate_clone = gate.clone();
        let thread = thread::Builder::new()
            .name("amulator-kqueue".to_string())
            .spawn(move || {
                let mut events = [libc::kevent {
                    ident: 0,
                    filter: 0,
                    flags: 0,
                    fflags: 0,
                    data: 0,
                    udata: std::ptr::null_mut(),
                }; 16];
                while !stop_clone.load(Ordering::Acquire) {
                    // SAFETY: `kq` is valid and `events` is a stack buffer.
                    let n = unsafe {
                        libc::kevent(
                            kq,
                            std::ptr::null(),
                            0,
                            events.as_mut_ptr(),
                            events.len() as i32,
                            std::ptr::null(),
                        )
                    };
                    if n <= 0 || stop_clone.load(Ordering::Acquire) {
                        break;
                    }
                    for ev in &events[..n as usize] {
                        let ident = ev.ident;
                        if ev.filter == libc::EVFILT_TIMER {
                            if ident == PIT_TIMER_IDENT {
                                gate_clone.wake_vcpu(0);
                            } else if (LAPIC_TIMER_BASE_IDENT..PIT_TIMER_IDENT).contains(&ident) {
                                gate_clone.wake_vcpu((ident - LAPIC_TIMER_BASE_IDENT) as u8);
                            } else {
                                gate_clone.wake();
                            }
                        } else {
                            gate_clone.wake();
                        }
                    }
                }
                let (lock, cv) = &*done_clone;
                *lock.lock().unwrap() = true;
                cv.notify_all();
            })?;

        Ok(Self {
            kq,
            gate,
            stop,
            done,
            thread: Some(thread),
        })
    }

    fn schedule_timer(&self, ident: usize, delay_ns: Option<u64>) {
        if self.stop.load(Ordering::Acquire) {
            return;
        }
        let ev = match delay_ns {
            Some(ns) if ns < 10_000 => {
                if ident == PIT_TIMER_IDENT {
                    self.gate.wake_vcpu(0);
                } else if (LAPIC_TIMER_BASE_IDENT..PIT_TIMER_IDENT).contains(&ident) {
                    self.gate.wake_vcpu((ident - LAPIC_TIMER_BASE_IDENT) as u8);
                }
                return;
            }
            Some(ns) => libc::kevent {
                ident,
                filter: libc::EVFILT_TIMER,
                flags: libc::EV_ADD | libc::EV_ENABLE | libc::EV_ONESHOT,
                fflags: libc::NOTE_NSECONDS,
                data: ns.min(isize::MAX as u64) as isize,
                udata: std::ptr::null_mut(),
            },
            None => libc::kevent {
                ident,
                filter: libc::EVFILT_TIMER,
                flags: libc::EV_DELETE,
                fflags: 0,
                data: 0,
                udata: std::ptr::null_mut(),
            },
        };
        // SAFETY: `self.kq` is valid until `Drop`; `ev` is a stack `kevent`.
        let rc =
            unsafe { libc::kevent(self.kq, &ev, 1, std::ptr::null_mut(), 0, std::ptr::null()) };
        if rc < 0 && delay_ns.is_some() {
            warn!(err = %std::io::Error::last_os_error(), "kqueue timer schedule failed");
        }
    }

    /// Arms or cancels the exact-deadline one-shot kqueue timer for `vcpu_id`'s LAPIC.
    pub fn schedule_lapic_timer(&self, vcpu_id: u8, delay_ns: Option<u64>) {
        self.schedule_timer(LAPIC_TIMER_BASE_IDENT + usize::from(vcpu_id), delay_ns);
    }

    /// Arms or cancels the exact-deadline one-shot kqueue timer for PIT channel 0.
    pub fn schedule_pit_timer(&self, delay_ns: Option<u64>) {
        self.schedule_timer(PIT_TIMER_IDENT, delay_ns);
    }

    /// Triggers an immediate wakeup through `EVFILT_USER`.
    pub fn trigger_user_wake(&self) {
        let ev = libc::kevent {
            ident: USER_WAKE_IDENT,
            filter: libc::EVFILT_USER,
            flags: 0,
            fflags: libc::NOTE_TRIGGER,
            data: 0,
            udata: std::ptr::null_mut(),
        };
        // SAFETY: `self.kq` is valid until `Drop`.
        unsafe {
            libc::kevent(self.kq, &ev, 1, std::ptr::null_mut(), 0, std::ptr::null());
        }
    }
}

#[cfg(unix)]
impl Drop for EventLoop {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        self.trigger_user_wake();
        let (lock, cv) = &*self.done;
        let guard = lock.lock().unwrap();
        let (guard, _) = cv
            .wait_timeout_while(guard, Duration::from_secs(2), |d| !*d)
            .unwrap();
        if *guard {
            if let Some(t) = self.thread.take() {
                let _ = t.join();
            }
        } else {
            warn!("amulator-kqueue thread did not exit within 2s");
        }
        // SAFETY: `self.kq` is owned by `EventLoop`.
        unsafe {
            libc::close(self.kq);
        }
    }
}

#[cfg(not(unix))]
pub struct EventLoop {
    gate: Arc<VcpuWakeGate>,
    state: Arc<(Mutex<WinEventState>, Condvar)>,
    thread: Option<thread::JoinHandle<()>>,
}

#[cfg(not(unix))]
#[derive(Default)]
struct WinEventState {
    stop: bool,
    user_wake: bool,
    timers: std::collections::HashMap<usize, std::time::Instant>,
}

#[cfg(not(unix))]
impl EventLoop {
    pub fn start(gate: Arc<VcpuWakeGate>) -> std::io::Result<Self> {
        let state = Arc::new((Mutex::new(WinEventState::default()), Condvar::new()));
        let state_clone = state.clone();
        let gate_clone = gate.clone();
        let thread = thread::Builder::new()
            .name("amulator-events".to_string())
            .spawn(move || {
                let (lock, cv) = &*state_clone;
                let mut st = lock.lock().unwrap();
                loop {
                    if st.stop {
                        break;
                    }
                    if st.user_wake {
                        st.user_wake = false;
                        drop(st);
                        gate_clone.wake();
                        st = lock.lock().unwrap();
                        continue;
                    }
                    let now = std::time::Instant::now();
                    let mut fired = Vec::new();
                    let mut next_deadline: Option<std::time::Instant> = None;
                    for (&ident, &dl) in &st.timers {
                        if dl <= now {
                            fired.push(ident);
                        } else if next_deadline.is_none_or(|cur| dl < cur) {
                            next_deadline = Some(dl);
                        }
                    }
                    for ident in &fired {
                        st.timers.remove(ident);
                    }
                    if !fired.is_empty() {
                        drop(st);
                        for ident in fired {
                            if ident == PIT_TIMER_IDENT {
                                gate_clone.wake_vcpu(0);
                            } else if (LAPIC_TIMER_BASE_IDENT..PIT_TIMER_IDENT).contains(&ident) {
                                gate_clone.wake_vcpu((ident - LAPIC_TIMER_BASE_IDENT) as u8);
                            } else {
                                gate_clone.wake();
                            }
                        }
                        st = lock.lock().unwrap();
                        continue;
                    }
                    if let Some(dl) = next_deadline {
                        let wait = dl.saturating_duration_since(now);
                        let (guard, _) = cv.wait_timeout(st, wait).unwrap();
                        st = guard;
                    } else {
                        st = cv.wait(st).unwrap();
                    }
                }
            })?;
        Ok(Self {
            gate,
            state,
            thread: Some(thread),
        })
    }

    fn schedule_timer(&self, ident: usize, delay_ns: Option<u64>) {
        let (lock, cv) = &*self.state;
        match delay_ns {
            Some(ns) if ns < 10_000 => {
                if ident == PIT_TIMER_IDENT {
                    self.gate.wake_vcpu(0);
                } else if (LAPIC_TIMER_BASE_IDENT..PIT_TIMER_IDENT).contains(&ident) {
                    self.gate.wake_vcpu((ident - LAPIC_TIMER_BASE_IDENT) as u8);
                }
            }
            Some(ns) => {
                let mut st = lock.lock().unwrap();
                st.timers
                    .insert(ident, std::time::Instant::now() + Duration::from_nanos(ns));
                cv.notify_all();
            }
            None => {
                let mut st = lock.lock().unwrap();
                st.timers.remove(&ident);
            }
        }
    }

    pub fn schedule_lapic_timer(&self, vcpu_id: u8, delay_ns: Option<u64>) {
        self.schedule_timer(LAPIC_TIMER_BASE_IDENT + usize::from(vcpu_id), delay_ns);
    }

    pub fn schedule_pit_timer(&self, delay_ns: Option<u64>) {
        self.schedule_timer(PIT_TIMER_IDENT, delay_ns);
    }

    pub fn trigger_user_wake(&self) {
        let (lock, cv) = &*self.state;
        let mut st = lock.lock().unwrap();
        st.user_wake = true;
        cv.notify_all();
    }
}

#[cfg(not(unix))]
impl Drop for EventLoop {
    fn drop(&mut self) {
        {
            let (lock, cv) = &*self.state;
            let mut st = lock.lock().unwrap();
            st.stop = true;
            cv.notify_all();
        }
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

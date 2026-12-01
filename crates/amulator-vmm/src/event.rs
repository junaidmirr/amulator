use std::os::fd::RawFd;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::Duration;

use amulator_hv::VcpuInterruptHandle;
use tracing::warn;

const TIMER_IDENT: usize = 1;
const USER_WAKE_IDENT: usize = 2;

/// Coordinates vCPU wakeups between `HLT` waits and `hv_vcpu_interrupt` kicks.
pub struct VcpuWakeGate {
    pending: Mutex<bool>,
    cvar: Condvar,
    handles: Mutex<Vec<Arc<dyn VcpuInterruptHandle>>>,
}

impl Default for VcpuWakeGate {
    fn default() -> Self {
        Self::new()
    }
}

impl VcpuWakeGate {
    pub fn new() -> Self {
        Self {
            pending: Mutex::new(false),
            cvar: Condvar::new(),
            handles: Mutex::new(Vec::new()),
        }
    }

    pub fn register_vcpu(&self, handle: Arc<dyn VcpuInterruptHandle>) {
        self.handles.lock().unwrap().push(handle);
    }

    /// Wakes any halted vCPU waiting in `wait()` and kicks running vCPUs out of HVF.
    pub fn wake(&self) {
        {
            let mut p = self.pending.lock().unwrap();
            *p = true;
            self.cvar.notify_all();
        }
        let handles = self.handles.lock().unwrap();
        for h in handles.iter() {
            h.interrupt();
        }
    }

    /// Blocks until `wake()` is called (replaces 1 ms polling in `HLT`).
    pub fn wait(&self) {
        let guard = self.pending.lock().unwrap();
        let mut guard = self.cvar.wait_while(guard, |p| !*p).unwrap();
        *guard = false;
    }
}

/// `kqueue`-backed event loop driving timer ticks and async device wakeups.
pub struct EventLoop {
    kq: RawFd,
    stop: Arc<AtomicBool>,
    done: Arc<(Mutex<bool>, Condvar)>,
    thread: Option<thread::JoinHandle<()>>,
}

impl EventLoop {
    pub fn start(gate: Arc<VcpuWakeGate>, timer_ms: isize) -> std::io::Result<Self> {
        // SAFETY: `kqueue()` takes no arguments and returns a new fd or -1.
        let kq = unsafe { libc::kqueue() };
        if kq < 0 {
            return Err(std::io::Error::last_os_error());
        }

        let changes = [
            libc::kevent {
                ident: TIMER_IDENT,
                filter: libc::EVFILT_TIMER,
                flags: libc::EV_ADD | libc::EV_ENABLE,
                fflags: 0,
                data: timer_ms,
                udata: std::ptr::null_mut(),
            },
            libc::kevent {
                ident: USER_WAKE_IDENT,
                filter: libc::EVFILT_USER,
                flags: libc::EV_ADD | libc::EV_CLEAR,
                fflags: 0,
                data: 0,
                udata: std::ptr::null_mut(),
            },
        ];
        // SAFETY: registering timer and user events on our valid `kq` fd.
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
                }; 8];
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
                    gate.wake();
                }
                let (lock, cv) = &*done_clone;
                *lock.lock().unwrap() = true;
                cv.notify_all();
            })?;

        Ok(Self {
            kq,
            stop,
            done,
            thread: Some(thread),
        })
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

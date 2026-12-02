use std::collections::VecDeque;
use std::ffi::{c_char, c_int, c_void};
use std::net::Ipv4Addr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Instant;

use tracing::{debug, warn};

use crate::{NetBackend, NetError, PortForward, Result};

const SLIRP_CONFIG_VERSION: u32 = 5;
const SLIRP_POLL_IN: c_int = 1 << 0;
const SLIRP_POLL_OUT: c_int = 1 << 1;
const SLIRP_POLL_PRI: c_int = 1 << 2;
const SLIRP_POLL_ERR: c_int = 1 << 3;
const SLIRP_POLL_HUP: c_int = 1 << 4;

const MAX_RX_QUEUE: usize = 256;

#[repr(C)]
struct Slirp {
    _private: [u8; 0],
}

type SlirpTimerCb = unsafe extern "C" fn(opaque: *mut c_void);
type SlirpAddPollCb = unsafe extern "C" fn(fd: c_int, events: c_int, opaque: *mut c_void) -> c_int;
type SlirpGetREventsCb = unsafe extern "C" fn(idx: c_int, opaque: *mut c_void) -> c_int;

#[repr(C)]
struct SlirpCb {
    send_packet: Option<unsafe extern "C" fn(*const c_void, usize, *mut c_void) -> isize>,
    guest_error: Option<unsafe extern "C" fn(*const c_char, *mut c_void)>,
    clock_get_ns: Option<unsafe extern "C" fn(*mut c_void) -> i64>,
    timer_new: Option<unsafe extern "C" fn(SlirpTimerCb, *mut c_void, *mut c_void) -> *mut c_void>,
    timer_free: Option<unsafe extern "C" fn(*mut c_void, *mut c_void)>,
    timer_mod: Option<unsafe extern "C" fn(*mut c_void, i64, *mut c_void)>,
    register_poll_fd: Option<unsafe extern "C" fn(c_int, *mut c_void)>,
    unregister_poll_fd: Option<unsafe extern "C" fn(c_int, *mut c_void)>,
    notify: Option<unsafe extern "C" fn(*mut c_void)>,
    init_completed: Option<unsafe extern "C" fn(*mut Slirp, *mut c_void)>,
    timer_new_opaque: Option<unsafe extern "C" fn(u32, *mut c_void, *mut c_void) -> *mut c_void>,
    register_poll_socket: Option<unsafe extern "C" fn(c_int, *mut c_void)>,
    unregister_poll_socket: Option<unsafe extern "C" fn(c_int, *mut c_void)>,
}

#[repr(C)]
struct SlirpConfig {
    version: u32,
    restricted: c_int,
    in_enabled: bool,
    vnetwork: libc::in_addr,
    vnetmask: libc::in_addr,
    vhost: libc::in_addr,
    in6_enabled: bool,
    vprefix_addr6: libc::in6_addr,
    vprefix_len: u8,
    vhost6: libc::in6_addr,
    vhostname: *const c_char,
    tftp_server_name: *const c_char,
    tftp_path: *const c_char,
    bootfile: *const c_char,
    vdhcp_start: libc::in_addr,
    vnameserver: libc::in_addr,
    vnameserver6: libc::in6_addr,
    vdnssearch: *const *const c_char,
    vdomainname: *const c_char,
    if_mtu: usize,
    if_mru: usize,
    disable_host_loopback: bool,
    enable_emu: bool,
    outbound_addr: *mut libc::sockaddr_in,
    outbound_addr6: *mut libc::sockaddr_in6,
    disable_dns: bool,
    disable_dhcp: bool,
    mfr_id: u32,
    oob_eth_addr: [u8; 6],
}

extern "C" {
    fn slirp_new(
        cfg: *const SlirpConfig,
        callbacks: *const SlirpCb,
        opaque: *mut c_void,
    ) -> *mut Slirp;
    fn slirp_cleanup(slirp: *mut Slirp);
    fn slirp_pollfds_fill_socket(
        slirp: *mut Slirp,
        timeout: *mut u32,
        add_poll: SlirpAddPollCb,
        opaque: *mut c_void,
    );
    fn slirp_pollfds_poll(
        slirp: *mut Slirp,
        select_error: c_int,
        get_revents: SlirpGetREventsCb,
        opaque: *mut c_void,
    );
    fn slirp_input(slirp: *mut Slirp, pkt: *const u8, pkt_len: c_int);
    fn slirp_add_hostfwd(
        slirp: *mut Slirp,
        is_udp: c_int,
        host_addr: libc::in_addr,
        host_port: c_int,
        guest_addr: libc::in_addr,
        guest_port: c_int,
    ) -> c_int;
}

struct SlirpTimer {
    cb: SlirpTimerCb,
    cb_opaque: usize,
    expire_ms: Option<i64>,
}

struct SharedState {
    rx_queue: Mutex<VecDeque<Vec<u8>>>,
    tx_queue: Mutex<VecDeque<Vec<u8>>>,
    waker: Mutex<Option<Arc<dyn Fn() + Send + Sync>>>,
    start: Instant,
    #[allow(clippy::vec_box)] // Stable heap pointer handed to libslirp
    timers: Mutex<Vec<Box<SlirpTimer>>>,
}

fn in_addr_from_ipv4(ip: Ipv4Addr) -> libc::in_addr {
    libc::in_addr {
        s_addr: u32::from_ne_bytes(ip.octets()),
    }
}

unsafe extern "C" fn cb_send_packet(buf: *const c_void, len: usize, opaque: *mut c_void) -> isize {
    if buf.is_null() || opaque.is_null() {
        return -1;
    }
    // SAFETY: `buf` is valid for `len` bytes during this callback; `opaque` points to `SharedState`.
    let (slice, state) = unsafe {
        (
            std::slice::from_raw_parts(buf.cast::<u8>(), len),
            &*opaque.cast::<SharedState>(),
        )
    };
    {
        let mut q = state.rx_queue.lock().unwrap();
        if q.len() < MAX_RX_QUEUE {
            q.push_back(slice.to_vec());
        }
    }
    if let Some(ref waker) = *state.waker.lock().unwrap() {
        waker();
    }
    len as isize
}

unsafe extern "C" fn cb_guest_error(msg: *const c_char, _opaque: *mut c_void) {
    if !msg.is_null() {
        // SAFETY: `msg` is a NUL-terminated C string from libslirp.
        let s = unsafe { std::ffi::CStr::from_ptr(msg) }.to_string_lossy();
        debug!(slirp_error = %s, "libslirp guest_error");
    }
}

unsafe extern "C" fn cb_clock_get_ns(opaque: *mut c_void) -> i64 {
    // SAFETY: `opaque` points to `SharedState` for the lifetime of `Slirp`.
    let state = unsafe { &*opaque.cast::<SharedState>() };
    state.start.elapsed().as_nanos() as i64
}

unsafe extern "C" fn cb_timer_new(
    cb: SlirpTimerCb,
    cb_opaque: *mut c_void,
    opaque: *mut c_void,
) -> *mut c_void {
    // SAFETY: `opaque` points to `SharedState`.
    let state = unsafe { &*opaque.cast::<SharedState>() };
    let mut timer = Box::new(SlirpTimer {
        cb,
        cb_opaque: cb_opaque as usize,
        expire_ms: None,
    });
    let ptr: *mut SlirpTimer = &mut *timer;
    state.timers.lock().unwrap().push(timer);
    ptr.cast::<c_void>()
}

unsafe extern "C" fn cb_timer_free(timer: *mut c_void, opaque: *mut c_void) {
    if timer.is_null() || opaque.is_null() {
        return;
    }
    // SAFETY: `opaque` points to `SharedState`.
    let state = unsafe { &*opaque.cast::<SharedState>() };
    let target = timer.cast::<SlirpTimer>();
    state
        .timers
        .lock()
        .unwrap()
        .retain(|t| !std::ptr::eq(&**t, target));
}

unsafe extern "C" fn cb_timer_mod(timer: *mut c_void, expire_time: i64, _opaque: *mut c_void) {
    if timer.is_null() {
        return;
    }
    // SAFETY: `timer` is a `SlirpTimer` owned by `SharedState::timers`.
    let t = unsafe { &mut *timer.cast::<SlirpTimer>() };
    t.expire_ms = Some(expire_time);
}

unsafe extern "C" fn cb_noop_fd(_fd: c_int, _opaque: *mut c_void) {}
unsafe extern "C" fn cb_noop_notify(_opaque: *mut c_void) {}

unsafe extern "C" fn cb_add_poll(fd: c_int, events: c_int, opaque: *mut c_void) -> c_int {
    // SAFETY: `opaque` points to `Vec<libc::pollfd>`.
    let fds = unsafe { &mut *opaque.cast::<Vec<libc::pollfd>>() };
    let mut p_events: i16 = 0;
    if (events & SLIRP_POLL_IN) != 0 {
        p_events |= libc::POLLIN;
    }
    if (events & SLIRP_POLL_OUT) != 0 {
        p_events |= libc::POLLOUT;
    }
    if (events & SLIRP_POLL_PRI) != 0 {
        p_events |= libc::POLLPRI;
    }
    let idx = fds.len() as c_int;
    fds.push(libc::pollfd {
        fd,
        events: p_events,
        revents: 0,
    });
    idx
}

unsafe extern "C" fn cb_get_revents(idx: c_int, opaque: *mut c_void) -> c_int {
    // SAFETY: `opaque` points to `Vec<libc::pollfd>`.
    let fds = unsafe { &*opaque.cast::<Vec<libc::pollfd>>() };
    let Some(pfd) = fds.get(idx as usize) else {
        return 0;
    };
    let mut revents: c_int = 0;
    if (pfd.revents & libc::POLLIN) != 0 {
        revents |= SLIRP_POLL_IN;
    }
    if (pfd.revents & libc::POLLOUT) != 0 {
        revents |= SLIRP_POLL_OUT;
    }
    if (pfd.revents & libc::POLLPRI) != 0 {
        revents |= SLIRP_POLL_PRI;
    }
    if (pfd.revents & libc::POLLERR) != 0 {
        revents |= SLIRP_POLL_ERR;
    }
    if (pfd.revents & libc::POLLHUP) != 0 {
        revents |= SLIRP_POLL_HUP;
    }
    revents
}

/// Safe `libslirp` user-mode NAT/DHCP/DNS backend running on a dedicated poll thread.
pub struct SlirpBackend {
    state: Arc<SharedState>,
    wake_write_fd: c_int,
    stop: Arc<AtomicBool>,
    worker: Option<thread::JoinHandle<()>>,
    forwards: Vec<PortForward>,
}

impl SlirpBackend {
    pub fn new(forwards: &[PortForward]) -> Result<Self> {
        let mut pipe_fds = [0 as c_int; 2];
        // SAFETY: `pipe_fds` is a valid 2-element array.
        if unsafe { libc::pipe(pipe_fds.as_mut_ptr()) } != 0 {
            return Err(NetError::Io(std::io::Error::last_os_error()));
        }
        let wake_read_fd = pipe_fds[0];
        let wake_write_fd = pipe_fds[1];
        // SAFETY: setting O_NONBLOCK on our newly created pipe fds.
        unsafe {
            libc::fcntl(wake_read_fd, libc::F_SETFL, libc::O_NONBLOCK);
            libc::fcntl(wake_write_fd, libc::F_SETFL, libc::O_NONBLOCK);
        }

        let state = Arc::new(SharedState {
            rx_queue: Mutex::new(VecDeque::new()),
            tx_queue: Mutex::new(VecDeque::new()),
            waker: Mutex::new(None),
            start: Instant::now(),
            timers: Mutex::new(Vec::new()),
        });

        let stop = Arc::new(AtomicBool::new(false));
        let (init_tx, init_rx) = std::sync::mpsc::channel::<Result<()>>();

        let worker_state = state.clone();
        let worker_stop = stop.clone();
        let forwards_owned = forwards.to_vec();

        let worker = thread::Builder::new()
            .name("amulator-slirp".to_string())
            .spawn(move || {
                // SAFETY: `SlirpConfig` and `SlirpCb` are valid C structs; `state_ptr` lives for thread duration.
                let slirp = unsafe { create_slirp(&worker_state) };
                if slirp.is_null() {
                    let _ = init_tx.send(Err(NetError::SlirpInit));
                    // SAFETY: `wake_read_fd` is owned by this thread.
                    unsafe {
                        libc::close(wake_read_fd);
                    }
                    return;
                }

                for fwd in &forwards_owned {
                    // SAFETY: `slirp` is valid and non-null.
                    let rc = unsafe {
                        slirp_add_hostfwd(
                            slirp,
                            c_int::from(fwd.is_udp),
                            in_addr_from_ipv4(Ipv4Addr::UNSPECIFIED),
                            c_int::from(fwd.host_port),
                            in_addr_from_ipv4(Ipv4Addr::new(10, 0, 2, 15)),
                            c_int::from(fwd.guest_port),
                        )
                    };
                    if rc != 0 {
                        warn!(?fwd, "slirp_add_hostfwd failed");
                        let _ =
                            init_tx.send(Err(NetError::HostForward(fwd.host_port, fwd.guest_port)));
                        // SAFETY: cleanup on init error.
                        unsafe {
                            slirp_cleanup(slirp);
                            libc::close(wake_read_fd);
                        }
                        return;
                    }
                }

                let _ = init_tx.send(Ok(()));
                run_slirp_loop(slirp, wake_read_fd, &worker_state, &worker_stop);

                // SAFETY: `slirp` and `wake_read_fd` are owned by this thread and no longer used.
                unsafe {
                    slirp_cleanup(slirp);
                    libc::close(wake_read_fd);
                }
            })?;

        init_rx.recv().map_err(|_| NetError::SlirpInit)??;

        Ok(Self {
            state,
            wake_write_fd,
            stop,
            worker: Some(worker),
            forwards: forwards.to_vec(),
        })
    }

    fn shutdown(&mut self) {
        self.stop.store(true, Ordering::Release);
        self.kick();
        if let Some(handle) = self.worker.take() {
            let _ = handle.join();
        }
        if self.wake_write_fd >= 0 {
            // SAFETY: `wake_write_fd` is owned by `SlirpBackend`.
            unsafe {
                libc::close(self.wake_write_fd);
            }
            self.wake_write_fd = -1;
        }
    }

    fn kick(&self) {
        let b = [1u8; 1];
        // SAFETY: `wake_write_fd` is a valid non-blocking pipe write fd.
        unsafe {
            libc::write(self.wake_write_fd, b.as_ptr().cast::<c_void>(), 1);
        }
    }
}

impl Drop for SlirpBackend {
    fn drop(&mut self) {
        self.shutdown();
    }
}

impl NetBackend for SlirpBackend {
    fn send_frame(&mut self, frame: &[u8]) -> std::io::Result<()> {
        if frame.is_empty() {
            return Ok(());
        }
        self.state
            .tx_queue
            .lock()
            .unwrap()
            .push_back(frame.to_vec());
        self.kick();
        Ok(())
    }

    fn recv_frame(&mut self) -> Option<Vec<u8>> {
        self.state.rx_queue.lock().unwrap().pop_front()
    }

    fn set_rx_waker(&mut self, waker: Arc<dyn Fn() + Send + Sync>) {
        *self.state.waker.lock().unwrap() = Some(waker);
    }

    fn reset_connections(&mut self) {
        let waker = self.state.waker.lock().unwrap().clone();
        let forwards = self.forwards.clone();
        self.shutdown();
        match Self::new(&forwards) {
            Ok(mut fresh) => {
                if let Some(w) = waker {
                    fresh.set_rx_waker(w);
                }
                *self = fresh;
            }
            Err(e) => {
                warn!("slirp reset_connections failed: {e}");
            }
        }
    }
}

unsafe fn create_slirp(state: &Arc<SharedState>) -> *mut Slirp {
    let cfg = SlirpConfig {
        version: SLIRP_CONFIG_VERSION,
        restricted: 0,
        in_enabled: true,
        vnetwork: in_addr_from_ipv4(Ipv4Addr::new(10, 0, 2, 0)),
        vnetmask: in_addr_from_ipv4(Ipv4Addr::new(255, 255, 255, 0)),
        vhost: in_addr_from_ipv4(Ipv4Addr::new(10, 0, 2, 2)),
        in6_enabled: false,
        vprefix_addr6: std::mem::zeroed(),
        vprefix_len: 0,
        vhost6: std::mem::zeroed(),
        vhostname: std::ptr::null(),
        tftp_server_name: std::ptr::null(),
        tftp_path: std::ptr::null(),
        bootfile: std::ptr::null(),
        vdhcp_start: in_addr_from_ipv4(Ipv4Addr::new(10, 0, 2, 15)),
        vnameserver: in_addr_from_ipv4(Ipv4Addr::new(10, 0, 2, 3)),
        vnameserver6: std::mem::zeroed(),
        vdnssearch: std::ptr::null(),
        vdomainname: std::ptr::null(),
        if_mtu: 1500,
        if_mru: 1500,
        disable_host_loopback: false,
        enable_emu: false,
        outbound_addr: std::ptr::null_mut(),
        outbound_addr6: std::ptr::null_mut(),
        disable_dns: false,
        disable_dhcp: false,
        mfr_id: 0,
        oob_eth_addr: [0; 6],
    };
    // `libslirp` stores the `SlirpCb` pointer rather than copying it, so it must be `'static`.
    static SLIRP_CBS: SlirpCb = SlirpCb {
        send_packet: Some(cb_send_packet),
        guest_error: Some(cb_guest_error),
        clock_get_ns: Some(cb_clock_get_ns),
        timer_new: Some(cb_timer_new),
        timer_free: Some(cb_timer_free),
        timer_mod: Some(cb_timer_mod),
        register_poll_fd: Some(cb_noop_fd),
        unregister_poll_fd: Some(cb_noop_fd),
        notify: Some(cb_noop_notify),
        init_completed: None,
        timer_new_opaque: None,
        register_poll_socket: Some(cb_noop_fd),
        unregister_poll_socket: Some(cb_noop_fd),
    };
    let opaque = Arc::as_ptr(state) as *mut c_void;
    slirp_new(&cfg, &SLIRP_CBS, opaque)
}

fn run_slirp_loop(slirp: *mut Slirp, wake_read_fd: c_int, state: &SharedState, stop: &AtomicBool) {
    let mut pollfds: Vec<libc::pollfd> = Vec::new();
    while !stop.load(Ordering::Acquire) {
        // Drain any guest TX packets first.
        loop {
            let pkt = state.tx_queue.lock().unwrap().pop_front();
            let Some(pkt) = pkt else { break };
            // SAFETY: `slirp` and `pkt` are valid on this thread.
            unsafe {
                slirp_input(slirp, pkt.as_ptr(), pkt.len() as c_int);
            }
        }

        pollfds.clear();
        pollfds.push(libc::pollfd {
            fd: wake_read_fd,
            events: libc::POLLIN,
            revents: 0,
        });

        let mut timeout: u32 = 500;
        // SAFETY: `slirp` and `pollfds` are valid; `cb_add_poll` appends to `pollfds`.
        unsafe {
            slirp_pollfds_fill_socket(
                slirp,
                &mut timeout,
                cb_add_poll,
                (&raw mut pollfds).cast::<c_void>(),
            );
        }

        let timeout_ms = (timeout as c_int).min(500);
        // SAFETY: `pollfds` is a valid slice of `pollfd` structs.
        let rc = unsafe {
            libc::poll(
                pollfds.as_mut_ptr(),
                pollfds.len() as libc::nfds_t,
                timeout_ms,
            )
        };

        // Drain wake pipe.
        if (pollfds[0].revents & libc::POLLIN) != 0 {
            let mut drain = [0u8; 64];
            // SAFETY: non-blocking read on `wake_read_fd`.
            while unsafe {
                libc::read(
                    wake_read_fd,
                    drain.as_mut_ptr().cast::<c_void>(),
                    drain.len(),
                )
            } > 0
            {}
        }

        // Drain any newly queued TX packets immediately before polling slirp sockets.
        loop {
            let pkt = state.tx_queue.lock().unwrap().pop_front();
            let Some(pkt) = pkt else { break };
            // SAFETY: `slirp` and `pkt` are valid.
            unsafe {
                slirp_input(slirp, pkt.as_ptr(), pkt.len() as c_int);
            }
        }

        let select_error = i32::from(rc < 0);
        // SAFETY: `slirp` and `pollfds` are valid.
        unsafe {
            slirp_pollfds_poll(
                slirp,
                select_error,
                cb_get_revents,
                (&raw const pollfds).cast::<c_void>().cast_mut(),
            );
        }

        // Fire any due libslirp timers.
        let now_ms = state.start.elapsed().as_millis() as i64;
        let mut due: Vec<(SlirpTimerCb, usize)> = Vec::new();
        {
            let mut timers = state.timers.lock().unwrap();
            for t in timers.iter_mut() {
                if let Some(exp) = t.expire_ms {
                    if now_ms >= exp {
                        t.expire_ms = None;
                        due.push((t.cb, t.cb_opaque));
                    }
                }
            }
        }
        for (cb, cb_opaque) in due {
            // SAFETY: `cb` and `cb_opaque` were provided by libslirp in `timer_new`.
            unsafe {
                cb(cb_opaque as *mut c_void);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn slirp_replies_to_dhcp_discover() {
        let mut backend = SlirpBackend::new(&[]).expect("SlirpBackend::new");
        let woken = Arc::new(AtomicBool::new(false));
        let woken_clone = woken.clone();
        backend.set_rx_waker(Arc::new(move || {
            woken_clone.store(true, Ordering::Release);
        }));

        // Minimal Ethernet + IPv4 + UDP + BOOTP/DHCP Discover frame.
        let mut frame = vec![0u8; 342];
        // Ethernet dst = broadcast, src = 52:54:00:12:34:56, ethertype = 0x0800
        frame[0..6].fill(0xff);
        frame[6..12].copy_from_slice(&[0x52, 0x54, 0x00, 0x12, 0x34, 0x56]);
        frame[12..14].copy_from_slice(&0x0800u16.to_be_bytes());
        // IPv4 header (20 bytes at offset 14)
        let ip_len = (frame.len() - 14) as u16;
        frame[14] = 0x45;
        frame[16..18].copy_from_slice(&ip_len.to_be_bytes());
        frame[22] = 64; // TTL
        frame[23] = 17; // UDP
        frame[30..34].fill(0xff); // dst 255.255.255.255
        let mut sum: u32 = 0;
        for i in (14..34).step_by(2) {
            sum += u32::from(u16::from_be_bytes([frame[i], frame[i + 1]]));
        }
        while (sum >> 16) != 0 {
            sum = (sum & 0xffff) + (sum >> 16);
        }
        let csum = !(sum as u16);
        frame[24..26].copy_from_slice(&csum.to_be_bytes());
        // UDP header (8 bytes at offset 34): src=68, dst=67
        let udp_len = (frame.len() - 34) as u16;
        frame[34..36].copy_from_slice(&68u16.to_be_bytes());
        frame[36..38].copy_from_slice(&67u16.to_be_bytes());
        frame[38..40].copy_from_slice(&udp_len.to_be_bytes());
        // BOOTP at offset 42: op=1, htype=1, hlen=6, xid, chaddr, magic cookie, DHCP Discover
        frame[42] = 1;
        frame[43] = 1;
        frame[44] = 6;
        frame[46..50].copy_from_slice(&0x1234_5678u32.to_be_bytes());
        frame[70..76].copy_from_slice(&[0x52, 0x54, 0x00, 0x12, 0x34, 0x56]);
        frame[278..282].copy_from_slice(&[99, 130, 83, 99]); // magic cookie
        frame[282..285].copy_from_slice(&[53, 1, 1]); // Option 53: DHCPDISCOVER
        frame[285] = 255; // End

        backend.send_frame(&frame).unwrap();

        let mut got = None;
        for _ in 0..100 {
            if let Some(pkt) = backend.recv_frame() {
                got = Some(pkt);
                break;
            }
            thread::sleep(Duration::from_millis(10));
        }
        let reply = got.expect("expected DHCP Offer from libslirp");
        assert!(woken.load(Ordering::Acquire));
        assert!(reply.len() > 280);
    }
}

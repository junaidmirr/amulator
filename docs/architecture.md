# Amulator Architecture (Phase 3b)

## Crate Boundaries

1. **`amulator-hv` (Hypervisor Abstraction Layer)**
   - Backend-agnostic traits: `Hypervisor`, `Vm`, `Vcpu`, `VcpuInterruptHandle`, `Reg`, `Segment`, `SegmentReg`, `MemPerm`, `VmExit`, `HvError`.
   - `HvfVcpu` mirrors QEMU's `macvm_set_cr0` / `enter_long_mode` / `sync_mode_after_exit` and exposes `hv_vcpu_interrupt` via `VcpuInterruptHandle` so I/O threads can kick a running vCPU immediately.
   - **HVF Multi-vCPU Limits:** HVF binds each `hv_vcpuid_t` to the OS thread that called `hv_vcpu_create` (`hv_vcpu_run` and `hv_vcpu_destroy` must run on that exact thread), allows only 1 VM per process, and supports up to `hv_vmx_get_max_vcpu_count` vCPUs per VM.

2. **`amulator-devices` (Platform Devices & Bus)**
   - `Device` trait and `Bus` routing PIO and MMIO ranges.
   - `Uart8250` (`0x3f8..=0x3ff`, IRQ 4), `Pic8259` (`0x20..=0x21`, `0xa0..=0xa1`), `Pit8254` (`0x40..=0x43` + port `0x61`), `PciHostBridge` (`0x0cf8..=0x0cff`).
   - `LapicCluster`: per-vCPU Local APIC state routed via thread-local `set_current_vcpu_id(id)` with `INIT` / `SIPI` / `Fixed` IPI delivery across vCPUs.

3. **`amulator-net` (Network Backend)**
   - `NetBackend` trait (`send_frame`, `recv_frame`, `set_rx_waker`) decoupled from VirtIO so a pure-Rust backend (e.g. `smoltcp`) can replace `libslirp` later.
   - `SlirpBackend`: safe FFI wrapper around `libslirp` providing DHCP (`10.0.2.15`), DNS (`10.0.2.3`), NAT, and host-to-guest port forwarding (`--forward tcp:5555-:5555`).
   - **Release Linking Note:** Current builds link dynamically against Homebrew's `libslirp` (`pkg-config --libs slirp`, which pulls in `glib-2.0`/`intl`). For standalone release binaries, build `libslirp` as a static archive (`libslirp.a` via Meson `-Ddefault_library=static`) or swap in a pure-Rust `NetBackend`.

4. **`amulator-virtio` (VirtIO Core & Transports)**
   - `VirtQueue` on `vm_memory::GuestMemory` with bounds checks, loop detection, and chain-length limits.
   - `VirtioDevice` trait shared across `VirtioMmio` (v2 modern) and `VirtioPci` (modern PCI capabilities + BAR0 MMIO + legacy INTx).
   - `VirtioRng`, `VirtioBlk` (worker-thread `pread`/`pwrite` + wake callback), and `VirtioNet` (`NetBackend` + RX wake callback).

5. **`amulator-vmm` (VMM Core)**
   - `event`: `kqueue` (`EVFILT_TIMER` + `EVFILT_USER`) + `VcpuWakeGate` (`Condvar` + `hv_vcpu_interrupt`) replacing 1 ms `HLT` polling.
   - `acpi`: `RSDP`, `XSDT`, `FADT`, `DSDT`, `FACS`, and `MADT` (per-vCPU LAPIC entries) at `0xE0000..0xE5000`.
   - `vmm`: one OS thread per vCPU (`--cpus N`), BSP + AP `SIPI` startup, `CPUID` topology, and `cpu_emul` MMIO/MSR/CR emulation.

6. **`amulator-gpu3d` & `VirtioGpu` 3D Threading (`--gpu virgl`)**
   - OpenGL/CGL contexts are thread-affine (`CGLSetCurrentContext` binds to one OS thread). `VirglService` in `amulator-gpu3d` spawns a single dedicated `"amulator-virgl"` render thread that creates and holds the CGL 3.2 Core context and owns all `virglrenderer` calls (`virgl_renderer_init`, `submit_cmd`, `transfer_*`, `create_fence`, `poll`, and `virgl_renderer_transfer_read_iov` scanout readback).
   - `VirtioGpu` (called from vCPU VM-exit threads) validates all guest sizes, resource IDs, context IDs, and iovec bounds up front, then sends commands to the render thread over a bounded `std::sync::mpsc` channel.
   - Commands with `VIRTIO_GPU_FLAG_FENCE` are held pending in `VirtioGpu` and are only completed in the used ring when `virglrenderer`'s `write_fence` callback fires on the render thread and kicks the vCPU via `VcpuWakeGate`. A lightweight poll timer ensures `virgl_renderer_poll()` drains completed GL fences even while vCPUs are halted.

7. **`amulator-audio` (Intel AC97 PCI + CoreAudio)**
   - `Ac97Pci` (`0x8086:0x2415`, NAM + NABM PIO BARs, 32-entry BDL validation against guest RAM, IOC/BUP/LVI, CIV/PICB position reporting, `Snapshot` support).
   - `HostAudio` (`cpal` CoreAudio) uses a lock-free SPSC ring buffer and `Condvar` pacing thread so vCPU threads never block on audio callbacks. `--mic` enables host microphone capture (requires macOS Microphone permission).

8. **`amulator-cli` (CLI & Window)**
   - `amulator run`, `amulator boot`, `amulator snapshot`, `amulator doctor`, `amulator run-test`.
   - Windowed UX: aspect-preserving resizable scaling (`--scale`), `Option+drag` multi-touch pinch, `Cmd+Left/Right` rotation (`VIRTIO_GPU_EVENT_DISPLAY`), `Cmd+V` host-to-guest clipboard paste, and `.apk` drag-and-drop install via ADB.

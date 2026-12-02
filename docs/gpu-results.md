# GPU Acceleration Results (Phase 5c & 5d)

Measured on macOS Intel (`x86_64`, `hw.cpufrequency=2000000000`) with `amulator boot --ram 2G --transport pci --forward tcp:5555-:5555` running Android-x86 9.0-r2 (`VIRT_WIFI=0`).

## Before / After Comparison (`--cpus 2`)

| Metric | Software (`--gpu software`, `HWACCEL=0`, `1080x1920`) | VirGL CGL (`--gpu virgl-cgl`, `HWACCEL=1`, `1280x768`, CPU readback) | VirGL ANGLE Metal + IOSurface (`--gpu virgl`, `HWACCEL=1`, `1280x768`, `500 µs` poll) |
| --- | --- | --- | --- |
| SurfaceFlinger GLES renderer | `Google SwiftShader, OpenGL ES 3.0` | `Red Hat, virgl, OpenGL ES 3.0 Mesa 19.3.5` | `Red Hat, virgl, OpenGL ES 2.0 Mesa 19.3.5` |
| Host GL backend | CPU (`softbuffer`) | macOS CGL 4.1 Core + `glReadPixels` | ANGLE Metal (`libEGL` + `libGLESv2`) + `EGL_ANGLE_iosurface_client_buffer` + `CALayer.contents` |
| Boot to `sys.boot_completed=1` | `24.95s` (cold) / `25.05s` (warm) | `25.02s` | `21.29s` |
| Idle host CPU | `2.7%` (`0.80s` in `30s`, warm boot after `120s` settle; `4.4%` with `--stats`) | `1.1%–1.6%` (home) | `7.7%` (post-Settings) |
| Settings scroll (`dumpsys gfxinfo`) | `105` frames in `5.73s` (`~18.3 fps`) | `161` frames in `6.83s` (`~23.6 fps`) | `174` frames in `5.69s` (`~30.6 fps`) |
| Janky frames | `105 / 105` (`100.00%`) | `93 / 161` (`57.76%`) | `87 / 174` (`50.00%`) (or `11.95%` when `data.img` settled; `0.97%` with `--cpus 4`) |
| Frame time 50th / 90th / 95th / 99th | `73 / 93 / 101 / 121 ms` | `21 / 93 / 133 / 150 ms` | `16 / 53 / 77 / 101 ms` |
| Fences (`--gpu-trace`) | N/A | `3210` created, `3210` signaled | `100%` signaled (`0` stuck) |
| `virgl` / shader errors | N/A | `340` (`Illegal shader 0`) | `0` (`ERRORS(0x12xx)=0`) |

## Phase 5d Root-Cause Measurements (`--gpu virgl`, ANGLE Metal + IOSurface)

### 1. Windowed Check (`--gpu-debug-overlay`, `--cpus 2`)
- Windowed Settings scroll (no `--headless`): `163` frames rendered, `75` janky (`46.01%`), `50th=14ms, 90th=85ms, 95th=133ms, 99th=200ms`, `128.9%` host CPU.
- Exit frame counter confirmed **`frames=533, iosurface=533, xrgb=0`** (`100%` zero-copy `IOSurface` presentation).

### 2. Per-Thread Host CPU (`sample`, 5s during Settings scroll, `2907` samples)

| Host Thread | Active Samples | Wait / Idle Samples | Notes |
| --- | --- | --- | --- |
| `amulator-vmm` (vCPU 0) | `2797 / 2907` (`96%`) | `110` | `1371` `hv_vmx_vcpu_run` + VM-exit handling |
| `vcpu-1` (vCPU 1) | `2707 / 2907` (`93%`) | `200` | `2019` `hv_vmx_vcpu_run` + VM-exit handling |
| `virtio-blk` (`data.img`) | `2306 / 2907` (`79%`) | `601` | `pread`/`write`/`fcntl` disk I/O |
| `amulator-virgl` | `848 / 2907` (`29%`) | `2059` | ANGLE Metal + `virglrenderer` |
| `main-thread` (`CALayer`) | `21 / 2907` (`< 1%`) | `2886` | `CATransaction` + `IOSurface` present |
| `amulator-kqueue` / `slirp` / `input` | `13 / 2907` (`< 1%`) | — | Negligible |

### 3. vCPU Scaling (`--cpus 1`, `2`, `4`, `--gpu virgl --headless`)

| `--cpus` | Frames | Jank % | 50th / 90th / 95th / 99th (ms) | Host CPU (% of 1 core) |
| --- | --- | --- | --- | --- |
| `1` | `216` | `25.93%` (`56/216`) | `11 / 34 / 42 / 93` | `94.0%` |
| `2` | `226` | `11.95%` (`27/226`) | `12 / 20 / 24 / 29` | `143.0%` |
| `4` | `206` | **`0.97%` (`2/206`)** | **`10 / 12 / 13 / 15`** | `157.6%` |

### 4. `--gpu-trace` Command Latency (`SUBMIT_3D` fence wait)
- **Before (`4 ms` `recv_timeout` fence poll)**: `SUBMIT_3D` `P50=4.740 ms`, `P90=19.210 ms`, `P99=38.824 ms`, `MAX=91.468 ms`; `RESOURCE_CREATE_3D` `P50=3.745 ms`, `P90=8.610 ms`, `MAX=60.544 ms`; `TRANSFER_FROM_HOST_3D` `P50=0.799 ms`, `P90=3.985 ms`, `MAX=20.456 ms`.
- **After (`500 µs` `recv_timeout` fence poll)**: `SUBMIT_3D` `P50=1.822 ms` (`-62%`), `P90=5.773 ms` (`-70%`), `P99=22.168 ms` (`-43%`), `MAX=101.318 ms`.

### 5. VSync & Main Cause
- Guest `SurfaceFlinger` uses `DRM_IOCTL_WAIT_VBLANK` + `DispSync` at 60 Hz (`16.67 ms`). With `--cpus 4`, jank is already `0.97%` (`99th=15ms`), proving vblank/frame pacing is healthy.
- **Main cause of `--cpus 2` jank**: guest vCPU contention (`system_server`, `SurfaceFlinger`, `Settings` UI/RenderThread, and `virtio-blk` sharing 2 vCPUs), compounded by the `4 ms` fence poll interval (now `500 µs`) and occasional `40–101 ms` Metal pipeline/shader compile spikes on `amulator-virgl`.

> [!NOTE]
> `--gpu virgl` (ANGLE Metal + IOSurface) and `--cpus 4` (on hosts with `>= 4` cores) are now the defaults, with automatic fallback to `--gpu software` if `virglrenderer` or ANGLE fails to initialize.

## Phase 5e 5-Run Warm-Boot Benchmark (`scripts/bench-settings.sh`, `--gpu virgl --headless`)

Each configuration was measured over 5 warm-boot runs (copying a pre-warmed `data-warm.img` before every run; 4 swipes `640 600 640 200 300` in Settings). Values are **median `[min .. max]`**. Raw per-run outputs are saved in [bench-5e-cpus2.txt](bench-5e-cpus2.txt) and [bench-5e-cpus4.txt](bench-5e-cpus4.txt).

| `--cpus` | Frames | Jank % | 50th (ms) | 90th (ms) | 95th (ms) | 99th (ms) | Host CPU % |
| --- | --- | --- | --- | --- | --- | --- | --- |
| `2` | `232 [230 .. 234]` | `0.00% [0.00% .. 13.91%]` | `5 [5 .. 7]` | `9 [8 .. 18]` | `9 [9 .. 19]` | `12 [10 .. 22]` | `109.8% [99.2% .. 115.7%]` |
| `4` | `227 [226 .. 232]` | **`0.00% [0.00% .. 2.59%]`** | `6 [5 .. 6]` | `7 [6 .. 13]` | `8 [6 .. 15]` | `11 [8 .. 18]` | `108.3% [101.3% .. 158.6%]` |

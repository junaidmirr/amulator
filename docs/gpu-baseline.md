# GPU Baseline (Software Rendering, `HWACCEL=0`)

Measured on macOS Intel (`x86_64`, `hw.cpufrequency=2000000000`) with `amulator boot --headless`, `--ram 2G --cpus 2 --transport pci --forward tcp:5555-:5555`, Android-x86 9.0-r2 (`HWACCEL=0 VIRT_WIFI=0`).

## Guest Graphics Stack

- **SurfaceFlinger GLES**: `Google Inc., Google SwiftShader, OpenGL ES 3.0 SwiftShader 4.1.0.7`
- **Available guest DRI/EGL libraries**:
  - `/vendor/lib64/dri/virtio_gpu_dri.so` (Mesa VirGL DRI driver present)
  - `/vendor/lib64/egl/libGLES_mesa.so`
  - `/vendor/lib64/egl/libEGL_swiftshader.so`, `libGLESv2_swiftshader.so`
- **Display**: `1080x1920`, `virtio_gpu` 2D scanout (`0 DRM emulated`), `DispSync` 60 Hz (`16666666 ns`).

## Settings Scroll Benchmark

4 vertical swipes (`input swipe 540 1400 540 400 300`) over `5.73s` in `com.android.settings`:

| Metric | Value |
| --- | --- |
| Elapsed time | `5.73s` |
| Total frames rendered (`gfxinfo`) | `105` (~`18.3 fps`) |
| Janky frames | `105 / 105` (`100.00%`) |
| Frame time 50th percentile | `73 ms` |
| Frame time 90th percentile | `93 ms` |
| Frame time 95th percentile | `101 ms` |
| Frame time 99th percentile | `121 ms` |
| Host CPU time growth | `10.24s` in `5.73s` (`178.9%` of 1 core) |

> [!NOTE]
> Standalone OpenGL ES APK installation was not run in this baseline; `dumpsys gfxinfo` on `com.android.settings` (which renders via SwiftShader GLES) was used to measure UI frame latency and host CPU saturation.

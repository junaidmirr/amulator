# GPU Acceleration Results (Phase 5b: `virtio-gpu` 3D + `virglrenderer`)

Measured on macOS Intel (`x86_64`, `hw.cpufrequency=2000000000`) with `amulator boot --headless --ram 2G --cpus 2 --transport pci --forward tcp:5555-:5555` running Android-x86 9.0-r2 (`VIRT_WIFI=0`).

## Guest Graphics Stack (`--gpu virgl`, `HWACCEL=1`)

- **SurfaceFlinger GLES**: `Red Hat, virgl, OpenGL ES 3.0 Mesa 19.3.5 (git-05099a8cca)`
- **Kernel DRM**: `[drm] virgl 3d acceleration enabled`, `number of scanouts: 1`, `number of cap sets: 2` (`id 1 max-version 1 max-size 308`, `id 2 max-version 2 max-size 1408`)
- **HALs**: `ro.hardware.gralloc = gbm`, `ro.hardware.hwcomposer = drm`
- **Host backend**: `virglrenderer` 1.3.0 on macOS CGL (OpenGL 4.1 / 3.2 Core shared contexts) on a dedicated `"amulator-virgl"` render thread; scanout presented via `virgl_renderer_transfer_read_iov` slow-path readback to `softbuffer`.

## Before / After Comparison

| Metric | Software (`--gpu software`, `HWACCEL=0`, `1080x1920`) | VirGL (`--gpu virgl`, `HWACCEL=1`, `1280x768`) |
| --- | --- | --- |
| SurfaceFlinger GLES renderer | `Google SwiftShader, OpenGL ES 3.0` | `Red Hat, virgl, OpenGL ES 3.0 Mesa 19.3.5` |
| Boot to `sys.boot_completed=1` | `24.95s` (cold) / `25.05s` (warm) | `25.02s` |
| Idle host CPU (home screen) | `2.7%` of 1 core (`0.80s` in `30s`, warm boot after `120s` settle; `4.4%` with `--stats`, `total=766–1117 exits/s`) | `1.1% – 1.6%` of 1 core (home screen); `39.2%` after Settings (first-boot `system_server`/`gms` I/O, not GPU polling) |
| Settings scroll (`dumpsys gfxinfo`) | `105` frames in `5.73s` (`~18.3 fps`), `100%` jank, `50th=73ms, 90th=93ms, 95th=101ms, 99th=121ms`, `178.9%` CPU | `161` frames in `6.83s` (`~23.6 fps`), `57.76%` jank (`93/161`), `50th=21ms, 90th=93ms, 95th=133ms, 99th=150ms`, `136.0%` CPU |
| Fences (`--gpu-trace`) | N/A | `3210` created, `3210` signaled (`0` stuck) |
| `Illegal resource` errors | N/A | `0` |

> [!NOTE]
> The `1280x768` resolution in `--gpu virgl` comes from Android-x86's `init.sh` (`video=${video:-1280x768}` for `*DRM*emulated`). With `MAX_BACKING_ENTRIES = 65536` and cumulative fence signaling (`fence_id <= fid`), `Settings` opens and scrolls cleanly with zero stuck fences and zero `Illegal resource` errors.

## Known Remaining Quirks (Deferred Beyond Phase 5b)

1. **Apple OpenGL 4.1 Core GLSL compiler**: Some `virglrenderer` TGSI-to-GLSL shaders emit `vec4(temp0).xxxx .x`, causing `vrend_compile_shader: Illegal shader 0` (`337` `CMD_SUBMIT_3D` `0x1200` errors during Settings scroll). Switching to ANGLE (Metal backend) in a future phase will eliminate Apple desktop GLSL quirks.
2. **Slow-path scanout readback**: `CMD_RESOURCE_FLUSH` currently uses `virgl_renderer_transfer_read_iov` to CPU memory for `softbuffer` (`IOSurface`/Metal zero-copy is deferred to a later phase).

# GPU Acceleration Results (Phase 5b: `virtio-gpu` 3D + `virglrenderer`)

Measured on macOS Intel (`x86_64`, `hw.cpufrequency=2000000000`) with `amulator boot --headless --ram 2G --cpus 2 --transport pci --forward tcp:5555-:5555` running Android-x86 9.0-r2 (`VIRT_WIFI=0`).

## Guest Graphics Stack (`--gpu virgl`, `HWACCEL=1`)

- **SurfaceFlinger GLES**: `Red Hat, virgl, OpenGL ES 3.0 Mesa 19.3.5 (git-05099a8cca)`
- **Kernel DRM**: `[drm] virgl 3d acceleration enabled`, `number of scanouts: 1`, `number of cap sets: 2` (`id 1 max-version 1 max-size 308`, `id 2 max-version 2 max-size 1408`)
- **HALs**: `ro.hardware.gralloc = gbm`, `ro.hardware.hwcomposer = drm`
- **Host backend**: `virglrenderer` 1.3.0 on macOS CGL (OpenGL 4.1 / 3.2 Core shared contexts) on a dedicated `"amulator-virgl"` render thread; scanout presented via `virgl_renderer_transfer_read_iov` slow-path readback to `softbuffer`.

## Before / After Comparison

| Metric | Software (`--gpu software`, `HWACCEL=0`) | VirGL (`--gpu virgl`, `HWACCEL=1`) |
| --- | --- | --- |
| SurfaceFlinger GLES renderer | `Google SwiftShader, OpenGL ES 3.0` | `Red Hat, virgl, OpenGL ES 3.0 Mesa 19.3.5` |
| Boot to `sys.boot_completed=1` | `24.95s` | `12s – 28s` (clean boots) |
| Idle host CPU (home screen) | `16.9% – 18.1%` of 1 core | `1.1% – 1.6%` of 1 core (`GRALLOC=gbm`) |
| Settings scroll (`dumpsys gfxinfo`) | `105` frames in `5.73s` (`~18.3 fps`), `100%` jank, `50th=73ms, 90th=93ms, 99th=121ms`, `178.9%` CPU | Blocked on `GRALLOC=gbm` by guest `drm_hwcomposer` (`could not create drm fb -22` -> `Failed to squash all -114` -> `sync_wait` on `surfaceflinger: 0`). With `GRALLOC=drm`: `8` frames (`50th=81ms, 90th=150ms`), `200.1%` CPU (`Illegal resource` in `RenderThread`). |

## Known Remaining Guest/Host Issues (Deferred Beyond Phase 5b)

1. **`drm_hwcomposer` + `gralloc.gbm` `sync_wait` hang**: On Android-x86 9.0-r2 (`Linux 4.19` `virtio-gpu`), `hwc-platform-drm-generic` fails `drmModeAddFB2` (`-22` / `EINVAL`) on `gralloc.gbm` buffers and `hwc-drm-compositor-worker` fails GL squash (`-114` / `EALREADY`), leaving a `surfaceflinger` release fence unsignaled (`fence active: 1 / 0`) when launching `Settings`.
2. **Cross-context shared resource lookup (`Illegal resource`)**: Under `GRALLOC=drm` / `RenderThread`, `virglrenderer` occasionally reports `VIRGL_ERROR_CTX_ILLEGAL_RESOURCE` on `TRANSFER3D` / `CREATE_OBJECT` across shared DRM prime buffers.
3. **Slow-path scanout readback**: `CMD_RESOURCE_FLUSH` currently uses `virgl_renderer_transfer_read_iov` to CPU memory for `softbuffer` (`IOSurface`/Metal zero-copy is deferred to a later phase).

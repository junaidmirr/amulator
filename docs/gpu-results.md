# GPU Acceleration Results (Phase 5c: ANGLE Metal + Zero-Copy `IOSurface`)

Measured on macOS Intel (`x86_64`, `hw.cpufrequency=2000000000`) with `amulator boot --headless --ram 2G --cpus 2 --transport pci --forward tcp:5555-:5555` running Android-x86 9.0-r2 (`VIRT_WIFI=0`).

## Before / After Comparison

| Metric | Software (`--gpu software`, `HWACCEL=0`, `1080x1920`) | VirGL CGL (`--gpu virgl-cgl`, `HWACCEL=1`, `1280x768`, CPU readback) | VirGL ANGLE Metal + IOSurface (`--gpu virgl`, `HWACCEL=1`, `1280x768`) |
| --- | --- | --- | --- |
| SurfaceFlinger GLES renderer | `Google SwiftShader, OpenGL ES 3.0` | `Red Hat, virgl, OpenGL ES 3.0 Mesa 19.3.5` | `Red Hat, virgl, OpenGL ES 2.0 Mesa 19.3.5` |
| Host GL backend | CPU (`softbuffer`) | macOS CGL 4.1 Core + `glReadPixels` | ANGLE Metal (`libEGL` + `libGLESv2`) + `EGL_ANGLE_iosurface_client_buffer` + `CALayer.contents` |
| Boot to `sys.boot_completed=1` | `24.95s` (cold) / `25.05s` (warm) | `25.02s` | `21.29s` |
| Idle host CPU | `2.7%` (`0.80s` in `30s`, warm boot after `120s` settle; `4.4%` with `--stats`, `total=766–1117 exits/s`) | `1.1%–1.6%` (home) / `39.2%` (post-Settings, first-boot GMS I/O) | `7.7%` (`0.77s` in `10s`, post-Settings) |
| Settings scroll (`dumpsys gfxinfo`) | `105` frames in `5.73s` (`~18.3 fps`) | `161` frames in `6.83s` (`~23.6 fps`) | **`168` frames in `5.42s` (`~31.0 fps`)** |
| Janky frames | `105 / 105` (`100.00%`) | `93 / 161` (`57.76%`) | `103 / 168` (`61.31%`) |
| Frame time 50th / 90th / 95th / 99th | `73 / 93 / 101 / 121 ms` | `21 / 93 / 133 / 150 ms` | **`21 / 65 / 85 / 113 ms`** |
| Scroll host CPU | `178.9%` of 1 core | `136.0%` of 1 core | `155.0%` of 1 core |
| Fences (`--gpu-trace`) | N/A | `3210` created, `3210` signaled | `2204` created, `2204` signaled (`0` stuck) |
| `virgl` / shader errors | N/A | `340` (`Illegal shader 0` on Apple GL 4.1 GLSL) | **`0`** (`ERRORS(0x12xx)=0`) |

> [!NOTE]
> `--gpu software` remains the default until Settings scroll jank is under 10%. Notice that the `VIRGL_LOG` / `CMD` trace confirmed zero `Illegal shader` and zero `0x12xx` errors on ANGLE Metal, and `EGL_ANGLE_iosurface_client_buffer` (`EGL_TEXTURE_2D`) was verified by `amulator-gpu3d` unit tests. Windowed `CALayer.contents` presentation was not visually inspected in a GUI session during this headless benchmark run.

# Host GPU Acceleration Options (macOS Intel -> Metal)

## Comparison

| Aspect | `virglrenderer` (+ `libepoxy` + ANGLE Metal / CGL) | `gfxstream` (+ ANGLE / MoltenVK) |
| --- | --- | --- |
| **Upstream & License** | Freedesktop `virglrenderer` (**MIT**), `libepoxy` (**MIT**), Google ANGLE (**BSD-3-Clause**) | AOSP `gfxstream` (**Apache-2.0**), MoltenVK (**Apache-2.0**), ANGLE (**BSD-3-Clause**) |
| **macOS Intel build** | Meson + Ninja (`virglrenderer` + `libepoxy`); works with CGL (host OpenGL, capped at GL 4.1) or ANGLE Metal (`libEGL`/`libGLESv2` -> Metal, as used by UTM/QEMU). | CMake / GN; requires Vulkan SDK/headers + MoltenVK ICD + ANGLE + AOSP `aemu-base` deps. Heavier multi-repo build on macOS. |
| **Android-x86 9.0 guest support** | **Built-in**: `/vendor/lib64/dri/virtio_gpu_dri.so` and `libGLES_mesa.so` are already in `system.sfs` (`HWACCEL=1` / `GRALLOC=gbm`). | **Not built-in**: requires `gralloc.goldfish` / `libGLESv2_emulation` / `virtio-gpu` context-init HALs not shipped in Android-x86 9.0-r2. |
| **Performance** | Translates guest Gallium3D/VirGL -> host GLES (ANGLE -> Metal). Eliminates SwiftShader CPU rasterization; 60 fps UI achievable. Multi-layer translation (`VirGL -> GLES -> Metal`). | Direct GLES/Vulkan command streaming (`gfxstream -> MoltenVK -> Metal`). Lower CPU overhead for modern Android (12+), especially Vulkan. |
| **Shipping / Binary Size** | Static `libvirglrenderer.a` (~2–3 MB) + `libepoxy` (~1 MB) + ANGLE Metal dylibs (~10–15 MB) or system CGL. | Static `libgfxstream_backend` (~10+ MB) + MoltenVK (~10 MB) + Vulkan loader + ANGLE (~15 MB). |
| **Risks** | ANGLE Metal lacks some desktop GL 4.x features unless `VIRGL_RENDERER_USE_GLES` is used; `virglrenderer` macOS EGL/IOSurface path needs minor glue. | Requires rebuilding guest Android HALs (`goldfish-opengl`) for Android-x86 9.0; much higher Phase 5a integration cost. |

## Recommendation

**Choose `virglrenderer` (with `VIRGL_RENDERER_USE_GLES` / `libepoxy`, targeting ANGLE Metal or host OpenGL/CGL for the initial spike).**

1. Android-x86 9.0-r2 already ships `virtio_gpu_dri.so` + `libGLES_mesa.so` (`HWACCEL=1`), so zero guest image changes are required.
2. `virglrenderer` is MIT-licensed, builds in seconds with `meson` + `ninja`, and has a small C API (`virgl_renderer_init`, `virgl_renderer_submit_cmd`, `virgl_renderer_resource_create`, `virgl_renderer_fill_caps`).
3. `gfxstream` remains the natural long-term target for Phase 4b/5b (Android 12+ with Vulkan/AEMU guest HALs), and the `virtio-gpu` 3D transport layer (`capsets`, `contexts`, `fences`, `IOSurface` scanout) is shared between both.

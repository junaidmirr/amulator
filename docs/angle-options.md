# ANGLE (Metal) Options for macOS `x86_64`

To eliminate Apple's desktop OpenGL 4.1 GLSL compiler rejections (`vrend_compile_shader: Illegal shader 0`) and enable Metal-backed `IOSurface` zero-copy scanout, `virglrenderer` can run in GLES mode against Google ANGLE (`libEGL.dylib` + `libGLESv2.dylib`) with the Metal backend (`EGL_PLATFORM_ANGLE_TYPE_METAL_ANGLE`).

## Comparison

| Option | Source / Artifact | Download / Build Size | Setup Time | Dependencies | License | Notes |
| --- | --- | --- | --- | --- | --- | --- |
| **1. `kivy/angle-builder` prebuilt** | `chromium-7151_rev1/angle-macos-x64.tar.gz` | `3.8 MB` tarball (`10.2 MB` unpacked: `libEGL.dylib` 363 KB, `libGLESv2.dylib` 9.8 MB + headers) | `< 5s` | macOS system frameworks only (`Metal`, `IOSurface`, `QuartzCore`, `Cocoa`, `OpenGL`) | BSD-3-Clause (`LICENSE` included) | Clean `x86_64` build with `EGL/eglext_angle.h` headers; only needs `install_name_tool -id @rpath/...` |
| **2. `utmapp/UTM` / `startergo/homebrew-angle`** | `Sysroot-macos-x86_64` (GH Actions) or `startergo/angle` tap | `~10–15 MB` (plus `gn`/`llvm`/`ninja` if building bottle on Intel, since bottle is `arm64_tahoe` only) | `10–25 min` on Intel (`x86_64` has no bottle in `angle.rb`) | Requires `startergo/gn`, `ninja`, `llvm` if built from tap | BSD-2-Clause formula / BSD-3-Clause ANGLE | UTM uses `Sysroot` in GH Actions; `startergo/angle` has no prebuilt `x86_64` bottle |
| **3. Browser-bundled (Firefox / Chromium / Electron)** | `/Applications/Firefox.app/Contents/MacOS/libEGL.dylib` + `libGLESv2.dylib` (8.2 MB) or Electron zip (`~100 MB`) | `~8–100 MB` | `< 10s` | Firefox dylibs link `@rpath/libmozglue.dylib`; no C headers | MPL-2.0 (Firefox) / BSD-3 (Chromium) | Missing `EGL/`/`GLES2/` headers; Firefox dylibs require `libmozglue.dylib` |
| **4. Build ANGLE from source** | `chromium.googlesource.com/angle/angle` via `depot_tools` (`gn` + `ninja`) | `~10–20 GB` checkout + build tree; `~10 MB` output dylibs | `20–45 min` | Requires `depot_tools` (`gn` not installed locally) | BSD-3-Clause | Full control over build flags, but heavy toolchain & disk footprint |

## Recommendation

**Pick Option 1 (`kivy/angle-builder` `chromium-7151_rev1/angle-macos-x64.tar.gz`)** extracted into `target/angle-dist/`.
- **Why**: Small (`3.8 MB` download, `10.2 MB` unpacked), BSD-3-Clause licensed, zero third-party runtime dependencies, includes `EGL/eglext_angle.h` (`EGL_PLATFORM_ANGLE_TYPE_METAL_ANGLE` and `EGL_ANGLE_iosurface_client_buffer`), and avoids installing `depot_tools` / `gn` or compiling Chromium's tree.
- We can still switch to a source-built ANGLE later without changing any Rust or `virglrenderer` code.

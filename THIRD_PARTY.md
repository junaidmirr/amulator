# Third-Party Notices

Amulator itself is dual-licensed under `MIT OR Apache-2.0`. Release archives produced by `scripts/package.sh` bundle the native dynamic libraries listed below.

**No Android or Linux guest images are bundled.** Guest images (such as Android-x86 9.0-r2 or Alpine Linux) are downloaded separately on demand by the user or helper scripts and verified against pinned SHA-256 checksums in [`CHECKSUMS.sha256`](CHECKSUMS.sha256).

## Bundled Native Libraries

| Library | Version | License | Source / Notes |
| --- | --- | --- | --- |
| `virglrenderer` (`libvirglrenderer.1.dylib`) | `1.1.0` | MIT | https://gitlab.freedesktop.org/virgl/virglrenderer (built in GLES mode against ANGLE) |
| `libepoxy` (`libepoxy.0.dylib`) | `1.5.10` | MIT | https://github.com/anholt/libepoxy |
| `ANGLE` (`libEGL.dylib`, `libGLESv2.dylib`) | Chrome `123.0.6312.107` | BSD-3-Clause | https://chromium.googlesource.com/angle/angle (macOS x86_64 Metal backend) |
| `libslirp` (`libslirp.0.dylib`) | `4.9.7` | BSD-3-Clause | https://gitlab.freedesktop.org/slirp/libslirp |
| `GLib` (`libglib-2.0.0.dylib`) | `2.90.2` | LGPL-2.1-or-later | https://gitlab.gnome.org/GNOME/glib |
| `gettext` (`libintl.8.dylib`) | `1.0` | LGPL-2.1-or-later | https://www.gnu.org/software/gettext/ |
| `PCRE2` (`libpcre2-8.0.dylib`) | `10.49` | BSD-3-Clause | https://github.com/PCRE2Project/pcre2 |
| `zstd` (`libzstd.1.dylib`) | `1.6.0` | BSD-3-Clause | https://github.com/facebook/zstd |

## Replacing LGPL Libraries (`GLib` and `gettext`)

`libslirp` dynamically links `libglib-2.0.0.dylib`, which in turn dynamically links `libintl.8.dylib` and `libpcre2-8.0.dylib`. Because they are loaded as shared libraries from `@executable_path/../lib/`, you can replace them with your own ABI-compatible build (for example from Homebrew or source) without rebuilding `amulator`:

```bash
cp /path/to/your/libglib-2.0.0.dylib lib/libglib-2.0.0.dylib
install_name_tool -id @executable_path/../lib/libglib-2.0.0.dylib lib/libglib-2.0.0.dylib
codesign --force -s - lib/libglib-2.0.0.dylib
```

Repeat the same `install_name_tool -id` + `codesign --force -s -` step if you also replace `lib/libintl.8.dylib`.

## Rust Crates

All Rust crate dependencies and their licenses are tracked in `Cargo.lock` and verified in CI via `cargo deny check` (`deny.toml`).

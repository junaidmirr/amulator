# Contributing to Amulator

Thank you for your interest in contributing to Amulator!

## Development Setup

### macOS Intel (`x86_64`)
- Rust stable toolchain (`rustfmt`, `clippy`)
- Xcode Command Line Tools (`codesign`, `install_name_tool`)
- Homebrew packages for building/testing: `libslirp`, `zstd`, `e2fsprogs`, `squashfs`, `cdrtools`
- ANGLE Metal (`target/angle-dist/`) and `virglrenderer` (`target/virglrenderer-dist/`) for 3D GPU support

### Windows (`x86_64-pc-windows-msvc`)
- Rust stable toolchain (`x86_64-pc-windows-msvc`) with Visual Studio Build Tools (MSVC C++ linker)
- **Windows Hypervisor Platform (WHPX)** enabled in *Turn Windows features on or off* (reboot required) to run VMs or `whpx` tests
- Optional: Android `platform-tools` (`adb.exe`) on `PATH`
- Current scope: WHPX hypervisor, 2D software display (`softbuffer` + in-window toolbar), pure-Rust ISO-9660 extraction, and built-in ext2 `data.img` formatting work out of the box; VirGL D3D11 and `libslirp` networking are in progress.

Build and test on Windows:
```powershell
cargo build --workspace
cargo test --workspace --lib -- --skip virgl_
cargo build --release -p amulator-cli -p amulator-manager
```

Cross-check Windows compilation from macOS:
```bash
cargo check --workspace --target x86_64-pc-windows-msvc
```

### Linux (`x86_64`, Experimental / Porting)
- Rust stable toolchain (`rustfmt`, `clippy`), C compiler (`gcc` or `clang`), `pkg-config`
- Native packages for Unix crates: `libslirp-dev`, `libzstd-dev`, `e2fsprogs`, `squashfs-tools`, `curl`, `tar` (plus `libvirglrenderer-dev` / `libegl-dev` when enabling 3D VirGL)
- Current scope: KVM is **not yet implemented** in [`crates/amulator-hv`](crates/amulator-hv/src/lib.rs) (only macOS `hvf` and Windows `whpx` exist today, and `HostHypervisor` is gated to those two targets).
- If you are contributing Linux support:
  1. Implement `crates/amulator-hv/src/kvm/` (`/dev/kvm`) against the `Hypervisor`, `Vm`, `Vcpu`, and `VcpuSnapshot` traits in [`crates/amulator-hv/src/traits.rs`](crates/amulator-hv/src/traits.rs).
  2. Export `HostHypervisor` for `all(target_os = "linux", target_arch = "x86_64")` in [`crates/amulator-hv/src/lib.rs`](crates/amulator-hv/src/lib.rs).
  3. Keep `amulator-display` using its non-macOS `softbuffer` + `WinToolbar` path and wire `amulator-gpu3d` to Linux `virglrenderer` / EGL when ready.

## Workflow

1. Run formatting, linting, and unit tests:
   ```bash
   cargo fmt --check
   cargo clippy --workspace --all-targets -- -D warnings
   cargo test --workspace --lib
   ```
2. Run signed Hypervisor.framework integration tests locally (requires a real Mac Intel host; hosted CI runners lack nested virtualization):
   ```bash
   ./scripts/run-hvf-tests.sh
   ```
3. Keep pull requests focused with small, logical commits. Every `unsafe` block must include a `// SAFETY:` comment explaining why the invariants hold.

## Licensing

By submitting a contribution, you agree that your work is dual-licensed under `MIT OR Apache-2.0`, as described in [`LICENSE`](LICENSE).

# Contributing to Amulator

Thank you for your interest in contributing to Amulator!

## Development Setup

Requirements on macOS Intel (`x86_64`):
- Rust stable toolchain (`rustfmt`, `clippy`)
- Xcode Command Line Tools (`codesign`, `install_name_tool`)
- Homebrew packages for building/testing: `libslirp`, `zstd`, `e2fsprogs`, `squashfs`, `cdrtools`
- ANGLE Metal (`target/angle-dist/`) and `virglrenderer` (`target/virglrenderer-dist/`) for 3D GPU support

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

# Amulator Snapshots Design (Phase 6)

## 1. Goals
- **Fast warm resume**: restore a booted Android-x86 guest to a live screen and working ADB in milliseconds rather than a ~22 s cold boot.
- **Untrusted snapshot safety**: every header field, section offset/length, page index, device queue size, and disk hash is validated and checksummed before mutating guest memory or hypervisor state.
- **Software GPU first**: snapshots support `--gpu software` (`2D` `VirtioGpu`) initially; `--gpu virgl` rejects snapshot save/restore with a clear error (see Section 6).

---

## 2. State Inventory

### 2.1 vCPU State (per vCPU)
- **General-purpose & instruction state**: `RAX..R15`, `RIP`, `RSP`, `RFLAGS`.
- **Control registers**: `CR0`, `CR2`, `CR3`, `CR4`, `CR8` (TPR).
- **Extended & VMCS controls**: `IA32_EFER`, `VMCS_CTRL_VMENTRY_CONTROLS`.
- **Segments & descriptor tables**: `CS`, `SS`, `DS`, `ES`, `FS`, `GS`, `TR`, `LDTR` (selector, base, limit, access rights), plus `GDTR` and `IDTR` (base, limit).
- **MSRs**: `IA32_STAR`, `IA32_LSTAR`, `IA32_CSTAR`, `IA32_SFMASK`, `IA32_KERNEL_GS_BASE`, `IA32_FS_BASE`, `IA32_GS_BASE`, `IA32_SYSENTER_CS`, `IA32_SYSENTER_ESP`, `IA32_SYSENTER_EIP`, `IA32_PAT`, `IA32_TSC_AUX`, `IA32_MISC_ENABLE`, `IA32_TSC_DEADLINE`.
- **FPU / SIMD**: `hv_vcpu_read_fpstate` / `hv_vcpu_write_fpstate` (FXSAVE/XSAVE buffer).
- **Interruptibility & pending events**: `VMCS_GUEST_INTERRUPTIBILITY`, `VMCS_GUEST_ACTIVITY_STATE` (active vs `HLT`), `VMCS_CTRL_VMENTRY_IRQ_INFO`, and VMM-side `halted` / pending IRQ state.
- **TSC continuity**: record `guest_tsc = hv_tsc_clock() + tsc_offset` (from `IA32_TIME_STAMP_COUNTER`) on save; on restore, set `hv_vcpu_set_tsc_relative(vcpu, saved_guest_tsc.wrapping_sub(hv_tsc_clock()))` so the guest TSC never jumps backward or forward abruptly.

### 2.2 Platform & Legacy Devices
- **LAPIC (per vCPU)**: `id`, `ldr`, `dfr`, `svr`, `tpr`, `isr[8]`, `irr[8]`, `tmr[8]`, `esr`, `icr_low`, `icr_high`, `lvt_timer`, `lvt_lint0`, `lvt_lint1`, `lvt_error`, `timer_init_count`, `timer_div_conf`, `timer_mode`, remaining timer deadline (`ns` relative to snapshot instant), and `tsc_deadline`.
- **PIC (`Pic8259`, master + slave)**: `irr`, `isr`, `imr`, `icw_step`, `icw[4]`, `vector_offset`, `elcr`.
- **PIT (`Pit8254`)**: 3 channels (`reload`, `mode`, `gate`, `out`, remaining `next_tick_ns`).
- **CMOS / RTC (`CmosRtc`)**: `index`, 128-byte NVRAM, `status_a/b/c`. On restore, the RTC time registers are refreshed to the current host UTC wall clock, and a one-time guest clock sync (`adb shell date` or guest time update) can align Android userspace time.
- **UART (`Uart16550`)**: `ier`, `iir`, `lcr`, `mcr`, `lsr`, `msr`, `scr`, `dll`, `dlm`, `rx_fifo`.
- **PCI (`PciBus`)**: 256-byte config space per BDF, assigned BAR addresses/sizes, command/status, interrupt line.
- **ACPI / VMM**: `pm1a_sts`, `pm1a_en`, `pm1a_cnt`, `ram_size`, `cpus`, `transport`, port-forward list.

### 2.3 VirtIO Devices
- **Common VirtIO transport state** (MMIO & PCI): `device_status`, `driver_features`, `queue_sel`, `isr_status`, `config_generation`, and per-queue (`ready`, `size`, `desc_addr`, `avail_addr`, `used_addr`, `last_avail_idx`, `last_used_idx`, `notify_off`).
- **`virtio-blk`**: `capacity_sectors`, `read_only`, flush all pending writes and `sync_all()` before saving.
- **`virtio-net`**: MAC address, link status. On restore, active host slirp TCP/UDP sockets cannot be migrated; `SlirpStack` is recreated cleanly with the saved `PortForward` rules so ADB (`tcp:5555-:5555`) and guest networking work immediately.
- **`virtio-rng`**: stateless beyond common queue state.
- **`virtio-input`**: device kind (`Keyboard` / `Tablet`), pending event queue.
- **`virtio-gpu` (2D)**: `width`, `height`, `scanout_resource`, `scanout_rect`, and `resources` map (`id`, `width`, `height`, `format`, `backing_iovs`, `pixels`). On restore, the active scanout is re-presented to the display sink.

---

## 3. Versioned File Format (`<snapshot_dir>/`)

A snapshot is stored as a directory containing:
1. `state.amsnap` — device, vCPU, VMM, and disk/network metadata.
2. `ram.bin` (or `ram.zst` when `--zstd` is requested) — sparse guest RAM.
3. `disk-<n>.img` — APFS `clonefile()` copy of each writable disk (`read_only == false`).

### 3.1 `state.amsnap` Container
- **Header (32 bytes, little-endian)**:
  - `magic`: `[u8; 8]` = `b"AMSNAP01"`
  - `format_version`: `u32` = `1`
  - `flags`: `u32` (bit `0`: `1` = `ram.zst`, `0` = `ram.bin`)
  - `ram_size`: `u64`
  - `section_count`: `u32` (must be `<= 256`)
  - `header_crc32`: `u32` (CRC-32 over bytes `0..28`)
- **Section Table (`section_count * 28` bytes)**:
  - `tag`: `[u8; 4]` (e.g. `VMM0`, `VCPU`, `LAPI`, `PIC0`, `PIT0`, `CMOS`, `UART`, `PCI0`, `VDEV`, `NET0`, `DISK`)
  - `version`: `u32`
  - `offset`: `u64`
  - `length`: `u64`
  - `crc32`: `u32`

### 3.2 `ram.bin` / `ram.zst` Sparse RAM Format
- **Page size**: `4096` bytes. Zero pages are omitted.
- **Header (40 bytes, little-endian)**:
  - `magic`: `[u8; 8]` = `b"AMRAM001"`
  - `version`: `u32` = `1`
  - `page_size`: `u32` = `4096`
  - `ram_size`: `u64`
  - `nonzero_pages`: `u64`
  - `index_crc32`: `u32` (CRC-32 over the `pfn` index array)
  - `data_offset`: `u32` (4096-byte aligned offset where page payloads begin)
- **Index**: `nonzero_pages` strictly increasing `u64` guest page frame numbers (`pfn`), padded with zeros to `data_offset`.
- **Payloads**: `nonzero_pages * 4096` raw bytes.
- **Lazy `mmap` restore (`ram.bin`)**: allocate the anonymous guest RAM reservation, then coalesce consecutive `pfn`s into contiguous runs and `mmap(MAP_PRIVATE | MAP_FIXED)` each run directly from `ram.bin` at `data_offset + run_start * 4096`. Pages fault in lazily on first guest access without copying the full RAM upfront.
- **`zstd` mode (`ram.zst`)**: the entire `ram.bin` stream is zstd-compressed (`ZSTD_compress` / `ZSTD_decompress`) and decompressed into guest RAM on restore (smaller file, slower start).

---

## 4. Untrusted Input Validation Rules
On load, every field is treated as untrusted:
1. Verify `magic`, `format_version == 1`, and `header_crc32`.
2. Reject `section_count > 256`, `offset < header_plus_table_end`, `offset + length > file_len` (checked arithmetic), overlapping sections, or `crc32` mismatch.
3. Reject `ram_size == 0`, `ram_size % 4096 != 0`, or `ram_size > 32 GiB`.
4. For `ram.bin` / `ram.zst`: verify `page_size == 4096`, `nonzero_pages <= ram_size / 4096`, strictly increasing `pfn` values (`pfn < ram_size / 4096`), `data_offset` alignment, `data_offset + nonzero_pages * 4096 <= file_len`, and `index_crc32`.
5. For `DISK`: compute SHA-256 of each read-only base image (`android.iso`, etc.) on save and refuse restore if the base image hash or size does not match.
6. For VirtIO queues/GPU resources: bound queue sizes (`<= 4096`), resource counts, and backing dimensions before restoring.

---

## 5. `Snapshot` Trait
```rust
pub trait Snapshot {
    fn snapshot_version(&self) -> u32 { 1 }
    fn save_state(&self, w: &mut SnapshotWriter) -> Result<()>;
    fn restore_state(&mut self, r: &mut SnapshotReader<'_>, version: u32) -> Result<()>;
}
```
All integers are encoded explicitly in little-endian (`SnapshotWriter` / `SnapshotReader`) with checked bounds on every read (`read_u8`, `read_u32`, `read_u64`, `read_bytes` capped by remaining length).

---

## 6. VirGL (`--gpu virgl`) Snapshot Research Note
Snapshots are supported with `--gpu software` first; `--gpu virgl` rejects snapshot save/restore with a clear error because:
1. **Opaque host GPU & `virglrenderer` state**: `virglrenderer` holds hundreds of host GLES/Metal objects (textures, buffers, FBOs, shaders, Metal pipelines, `EGLContext`s, `IOSurface`s) and internal Gallium/TGSI/GLSL state that `virglrenderer` does not serialize to disk.
2. **Two viable future paths**:
   - **Command record/replay**: intercept and log all `RESOURCE_CREATE_3D`, `CTX_CREATE`, `CTX_ATTACH_RESOURCE`, `TRANSFER_TO_HOST_3D`, and `SUBMIT_3D` commands and replay them on restore.
     - *Cost*: ~2–3 weeks (command stream compaction, resource ID remapping, host replay).
     - *Risk*: unbounded log growth for long sessions and subtle host driver state drift across ANGLE/Metal versions.
   - **Restart guest graphics stack on restore**: serialize only `virtio-gpu` resource IDs/metadata + guest RAM, reset `virglrenderer` on restore, and trigger a guest `SurfaceFlinger` / `hwcomposer` / `Mesa` GPU reset.
     - *Cost*: ~1–2 weeks (guest `drm_hwcomposer` + `SurfaceFlinger` restart / context-loss handling).
     - *Risk*: Android 9 `drm_hwcomposer` + `Mesa 19.3` may crash or lose foreground app surfaces on `EGL_CONTEXT_LOST` without guest-side patches.

For now, `amulator` keeps `--gpu virgl` as the default for cold boots and adds `--quick` (which uses `--gpu software` + snapshot restore for sub-2s resume), printing the active mode and reason.

## 7. Measured Snapshot Results (`--cpus 2`, `--ram 2G`, `--gpu software`)

Measured on macOS Intel (`x86_64`) with Android-x86 9.0-r2 (`HWACCEL=0`, `VIRT_WIFI=0`), `android-x86_64-9.0-r2.iso` (`:ro`, SHA-256 verified on restore), and `data.img` (APFS `clonefile()`):

| Mode | Save Time | Restore to ADB (`sys.boot_completed=1`) | RAM File Size (physical) | `state.amsnap` | Disk (`clonefile`) | Marker Persisted |
| --- | --- | --- | --- | --- | --- | --- |
| Cold/warm boot (baseline) | — | `24.76 s` | — | — | — | — |
| `raw-mmap` (`ram.bin`, sparse `MAP_PRIVATE`) | `12.24 s` | **`4.69 s`** | `1934.7 MiB` | `7.9 MiB` | O(1) APFS CoW | `snap_ok_123` |
| `zstd` (`ram.zst`, level 3) | `20.30 s` | `9.16 s` | **`761.4 MiB`** (`-60.6%`) | `7.9 MiB` | O(1) APFS CoW | `snap_ok_123` |

## 8. Phase 6b Fast Restore & `drop_caches` Results (`--cpus 4`, `--ram 2G`, `--gpu software`)

| Variant | Save Time | `ram` Physical Size | `meta` (incl. `sha256` + `clone`) | `ram` (`mmap`/decomp) | `dev+vcpu` | First Frame (`total_pre_run`) | ADB Ready |
| --- | --- | --- | --- | --- | --- | --- | --- |
| `raw-mmap` (`--no-drop-caches`, 1-thread SHA-256) | `9.22 s` | `1844.1 MiB` | `3440.0 ms` (`3370.4 ms` sha256) | `0.2 ms` | `11.8 ms` | `3.46 s` | `4.26 s` |
| `zstd` (`--no-drop-caches`, 1-thread SHA-256) | `21.18 s` | `672.9 MiB` | `3393.4 ms` (`3329.8 ms` sha256) | `4688.9 ms` | `10.6 ms` | `8.10 s` | `8.26 s` |
| `raw-mmap` (`drop_caches`, 1-thread SHA-256) | `7.27 s` | `1844.1 MiB` | `3438.7 ms` (`3377.6 ms` sha256) | `0.2 ms` | `10.8 ms` | `3.45 s` | `4.25 s` |
| **`raw-mmap` (`drop_caches`, parallel SHA-256 + `MADV_WILLNEED`)** | **`7.27 s`** | `1844.1 MiB` | **`867.1 ms` (`806.0 ms` sha256)** | `37.6 ms` | `11.9 ms` | **`0.92 s`** | **`1.11 s`** |

- **20-cycle Android `--cpus 4` restore stress test**: `20/20` passed (`min=1.12 s`, `median=1.15 s`, `max=2.23 s`).
- **Note on `drop_caches`**: `sync && echo 3 > /proc/sys/vm/drop_caches` reduced save time (`9.22 s -> 7.27 s`) by flushing dirty buffers cleanly, while `ram.bin` physical size stayed `1844.1 MiB` because Linux `drop_caches` frees page-cache pages without zeroing their contents.



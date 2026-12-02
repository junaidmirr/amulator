# Phase 8a Baseline (`phase-8a` @ `223b5f4`)

Measured on macOS Intel (`x86_64`, Intel Core i5-1038NG7 CPU @ 2.00GHz, 4 cores) before starting Phase 8a changes.

## 1. Signed HVF Suite (`./scripts/run-hvf-tests.sh`)

- **Result:** `16 passed; 0 failed; 0 ignored` in `386.64s` (`--test-threads=1`).
- Passing tests:
  - `android_x86_boots_with_virgl_renderer` (`35.27s` standalone)
  - `hvf_alpine_ext4_exec_and_acpi_poweroff`
  - `hvf_android_20_restore_cycles` (`8.71s` standalone)
  - `hvf_android_run_quick_e2e` (`40.54s` standalone)
  - `hvf_android_x86_boots_to_adb_boot_completed`
  - `hvf_boots_alpine_linux_to_init`
  - `hvf_boots_bzimage_and_prints_ok`
  - `hvf_runs_hello_guest_real_and_long_mode`
  - `hvf_smp_two_vcpus_stress`
  - `hvf_snapshot_20_cycles_and_fuzz_reject`
  - `hvf_snapshot_alpine_roundtrip`
  - `hvf_tsc_save_restore_preserves_rdtsc`
  - `hvf_virtio_blk_dd_100mb_checksum`
  - `hvf_virtio_blk_persists_across_reboot`
  - `hvf_virtio_net_mmio_dhcp_ping_wget_and_forward`
  - `hvf_virtio_net_pci_dhcp_and_ping`

## 2. Boot & Restore Timings

- **Cold VirGL boot (`android_x86_boots_with_virgl_renderer`):** `35.27s` total test time (`[gpu] active mode: virgl (ANGLE Metal)`).
- **20-cycle Android restore (`hvf_android_20_restore_cycles`, `--cpus 4`, `--gpu software`, cached SHA-256):**
  - First frame (`total_pre_run`): **`104.2 ms` median** (`87.8 ms` min, `126.1 ms` max)
  - ADB ready: **`0.343 s` median** (`0.310 s` min, `1.341 s` max)
- **`amulator run --quick` E2E (`hvf_android_run_quick_e2e`):**
  - First frame (`total_pre_run`): **`572.9 ms`**
  - ADB ready: **`3.497 s`**

## 3. Settings Scroll (`./scripts/bench-settings.sh --runs 5 --cpus 4 --gpu virgl`)

Raw output saved in `target/bench/phase8a-baseline-settings.txt` (untracked `target/`).

| Run | Frames | Jank | 50th / 90th / 95th / 99th (ms) | Host CPU % |
| --- | --- | --- | --- | --- |
| 1 | `227` | `1 (0.44%)` | `6 / 11 / 12 / 14` | `131.1%` |
| 2 | `226` | `1 (0.44%)` | `7 / 9 / 11 / 14` | `134.3%` |
| 3 | `228` | `0 (0.00%)` | `5 / 6 / 7 / 8` | `107.8%` |
| 4 | `231` | `3 (1.30%)` | `6 / 9 / 10 / 17` | `179.7%` |
| 5 | `229` | `0 (0.00%)` | `5 / 7 / 8 / 9` | `137.9%` |
| **Median `[min .. max]`** | **`228.00 [226 .. 231]`** | **`0.44% [0.00% .. 1.30%]`** | **`6 / 9 / 10 / 14`** | **`134.30% [107.8 .. 179.7]`** |

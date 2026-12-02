# Cold Boot Timeline & Optimization (Phase 6)

Measured on macOS Intel (`x86_64`) with Android-x86 9.0-r2 (`--ram 2G --cpus 4 --transport pci --gpu virgl --headless`, `HWACCEL=1 VIRT_WIFI=0`).

## 1. Cold Boot Timeline Breakdown

| Stage | Fresh `data.img` (`console=ttyS0 nokaslr`) | Pre-warmed `data.img` + `quiet mitigations=off tsc=reliable` | Delta |
| --- | --- | --- | --- |
| Kernel decompress + boot (`Freeing unused kernel image memory`) | `1.45 s` | — (suppressed by `quiet`) | — |
| `initrd` mount (`loop1` + `vdb`) -> `init` stage 1/2 | `1.98 s` | — | — |
| Android `init` + `ueventd` + `Zygote` start (`boot_progress_start`) | `5.88 s` | `5.02 s` | `-0.85 s` |
| `Zygote` preload (`preload_start` -> `preload_end`) | `9.23 s -> 13.12 s` (`3.89 s`) | `7.70 s -> 9.33 s` (`1.63 s`) | `-2.26 s` |
| `PackageManagerService` system scan (`pms_system_scan_start` -> `pms_data_scan_start`) | `16.47 s -> 23.67 s` (`7.20 s`) | `10.56 s -> 12.87 s` (`2.31 s`) | `-4.89 s` |
| `AMS` ready (`boot_progress_ams_ready`) | `28.29 s` | `14.66 s` | `-13.63 s` |
| `enable_screen` -> `sf_stop_bootanim` | `35.97 s -> 37.08 s` | `18.67 s -> 19.70 s` | `-17.38 s` |
| **ADB `sys.boot_completed=1`** | **`37.80 s`** | **`20.44 s`** | **`-17.36 s` (`-45.9%`)** |

## 2. Changes Applied
1. **Pre-warmed `data.img` (`WARM=1 ./scripts/make-data-disk.sh`)**: boots once, waits 20 s after `sys.boot_completed=1` for first-boot package/dexopt/GMS initialization to settle, and shuts down cleanly. Eliminates `~17 s` of first-boot `PackageManager`/`ActivityManager` work on subsequent boots.
2. **Kernel command line**: `quiet mitigations=off tsc=reliable` avoids serial `ttyS0` PIO exit overhead during early boot, Spectre/Meltdown retpolines inside the guest, and clocksource watchdog calibration.
3. **Snapshot fast resume (`--restore`)**: restores to `sys.boot_completed=1` and live ADB in **`4.69 s`** (`raw-mmap`) or **`9.16 s`** (`zstd`).

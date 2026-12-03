# Modern Android (13+) x86_64 Image Options

Research summary for **Phase 9a** (time-boxed spike to boot Android 13+ on Amulator).

## Comparison Table

| Option | Android Version | Kernel | Boot Layout | Expected Devices | Size | License | Scriptable Download + Hash |
| --- | --- | --- | --- | --- | --- | --- | --- |
| **BlissOS 16.9.7 FOSS** (`Bliss-v16.9.7-x86_64-OFFICIAL-foss-20241011.iso`) | **13** (API 33, verified) | Linux **6.1.112-gloria-xanmod1** (verified from bzImage) | ISO (`kernel` + `initrd.img` + `system.efs`, verified) | **Verified from `android.cfg`/`init`:** `virtio-blk` (`/dev/vd*`), `virtio-gpu` (`HWC=drm_minigbm`, `GRALLOC=minigbm_arcvm`, or `nomodeset HWACCEL=0`), SSE4.2 CPU; **Unverified until boot:** `virtio-net`, `virtio-input`, AC97/`virtio-snd`, 8250 UART | **2.18 GiB** (`2,342,518,784` bytes, verified) | AOSP Apache 2.0 + GPLv2 (no proprietary GApps) | **Yes** — direct SourceForge URL + `.sha256` (`735cb962...`, verified) |
| **BlissOS 16.9.7 GApps** (`Bliss-v16.9.7-x86_64-OFFICIAL-gapps-20241011.iso`) | **13** (API 33) | Linux **6.1.x** LTS | ISO (`kernel` + `initrd.img` + `system.sfs`) | Same as BlissOS 16.9.7 FOSS | ~2.5+ GiB | Mixed (includes proprietary Google Apps / GMS) | **Yes** — SourceForge URL + `.sha256` (`17137711...`) |
| **BlissOS 17** (Android 14) | **14** (API 34) | Linux **6.x** | ISO | Same as BlissOS 16 | ~2.3 GiB | AOSP Apache 2.0 + GPLv2 | **No** — public generic x86_64 PC ISO releases are currently paused/restructured |
| **AOSP Cuttlefish** (`aosp_cf_x86_64_phone`) | **14 / 15** | GKI **6.1 / 6.6** | `boot.img` v4 + `init_boot.img` + `vendor_boot.img` + dynamic `super.img` + `vbmeta.img` | `virtio-blk`, `virtio-net`, `virtio-gpu` (`gfxstream`/`virgl`), **`virtio-console`**, **`virtio-vsock`**, `virtio-input`, `virtio-snd` | **~7–8.5 GB** (`super.img` alone) | Apache 2.0 (AOSP) + GPLv2 (GKI) | **Difficult** — `ci.android.com` uses rotating build IDs without a static pinned URL/hash |

## Recommendation: **BlissOS 16.9.7 FOSS**

Try **`Bliss-v16.9.7-x86_64-OFFICIAL-foss-20241011.iso`** first:

1. **Boot compatibility:** Uses the same `bzImage` (`kernel`) + `initrd.img` + `virtio-blk` ISO/data layout as Android-x86 9.0-r2, so we can test kernel boot, CPUID/MSR, ACPI, and userspace immediately without building an Android `bootimg` v4 / `vendor_boot` / `super.img` loader first.
2. **Device compatibility:** Expects standard PCI/VirtIO devices Amulator already implements (`virtio-blk`, `virtio-net`, `virtio-gpu` with Mesa VirGL, `virtio-input`, AC97/UART) rather than requiring `virtio-vsock`, `virtio-console`, and `gfxstream` up front (as Cuttlefish does).
3. **Clean licensing & reproducible fetch:** Open-source FOSS build (no proprietary GMS) with a verified SourceForge URL (`2,342,518,784` bytes) and pinned SHA-256 (`735cb962ec6bd92b62eb82a812831a38d79a0dfdf12b7973d2d0f7ab001ba68e`).

---

## Phase 9a Spike Results (BlissOS 16.9.7 FOSS)

### 1. Display & GPU Findings
- **Software GPU (`--gpu software`) unsupported on this image:**
  - With `nomodeset` (which Amulator's Android-x86 9 default cmdline uses), Linux 6.1.112 logs `virtio_gpu: nomodeset blocks driver`, `/dev/dri` is not created, and `SurfaceFlinger` aborts in `DrmHwcTwo::Init`.
  - Removing `nomodeset` lets `virtio_gpu` attach (`/dev/dri/card0`, `/dev/dri/renderD128`), but `HWACCEL=0` still loads `/vendor/lib64/egl/libGLES_mesa.so`, which segfaults in `dri2_initialize_android+1231` at `0x0`.
  - Inspecting `/system/lib64/egl` (`libGLES_android.so`, `libGLES_mesa.so`) and `/vendor/lib64/egl` (`libGLES_mesa.so`) confirms **no SwiftShader** (`libGLESv2_swiftshader.so`) is present. `libGLES_android.so` only implements GLESv1, which Android 13 SurfaceFlinger rejects. **Software GPU is unsupported on this image.**
- **VirGL GPU (`--gpu virgl`) works:**
  - Booting with `--gpu virgl --ram 4G --cpus 4 --transport pci` and cmdline `console=ttyS0 earlyprintk=serial,ttyS0 nokaslr root=/dev/ram0 SRC=/ DATA=/dev/vdb HWC=drm_minigbm GRALLOC=minigbm_arcvm video=1080x1920` brings up `SurfaceFlinger` cleanly and renders the Setup Wizard / Home screen (`docs/img/bliss_home.png`, `1080x1920`, 100% non-black pixels, `frames=914, iosurface=914, xrgb=0` in windowed test).

### 2. ADB & Boot Time
- **Why `adb` initially reported `device offline`:** `adbd` starts early during `BootAnimation` while `/data` is still finishing setup or before `sys.boot_completed=1`, causing `adb connect 127.0.0.1:5555` to see `offline` (`transport_id`) until boot completes. Once `sys.boot_completed=1`, `adb` transitions to `device` with no RSA prompt because `scripts/make-data-disk.sh` seeds `/data/property/persist.adb.tcp.port=5555` and `/data/misc/adb/adb_keys` (`ro.adb.secure=1`).
- **Options for enabling ADB over TCP without RSA prompts:**
  1. Seed `/data/property/persist.adb.tcp.port=5555` + `/data/misc/adb/adb_keys` via `make-data-disk.sh` (chosen; already implemented, no guest image modification).
  2. Set `service.adb.tcp.port=5555` + `ro.adb.secure=0` in `initrd.img` / kernel cmdline (requires modifying guest properties/security).
- **Boot time to `sys.boot_completed=1`:**
  - **First boot** (fresh 8192 MiB `data.img`): **59s**
  - **Warm boot**: **24s–29s** (24s and 25s observed in separate warm runs; 29s in one run)

### 3. Interrupts (`PCI INT A: no GSI` / `/proc/interrupts`)
- Kernel logs `PCI INT A: no GSI` for PCI devices during probe because DSDT `_SB_.PCI0` has no `_PRT` and Amulator has no IOAPIC device at `0xfec0_0000`.
- All VirtIO-PCI devices (`virtio0`–`virtio5`) and AC97 (`snd_intel8x0`) successfully fall back to legacy **`XT-PIC` INTx** routing verified in `/proc/interrupts`:
  - `IRQ 9`: `acpi, virtio5`
  - `IRQ 10`: `virtio1`
  - `IRQ 11`: `snd_intel8x0, virtio0`
  - `IRQ 12`: `virtio4`
  - `IRQ 14`: `virtio2`
  - `IRQ 15`: `virtio3`
- No DSDT `_PRT` was added because adding IOAPIC routing without an IOAPIC device would break interrupts.

### 4. Input, Audio, APKs & ARM Translator
- **Input (`dumpsys input`):** `Amulator Keyboard` (`KEYBOARD | ALPHAKEY`, `/dev/input/event1`), `Amulator Tablet` (`TOUCH`, `/dev/input/event2`), `Amulator MultiTouch` (`TOUCH | TOUCH_MT`, `/dev/input/event3`), and `Android Power Button` (`KEYBOARD`, `/dev/input/event4`) all register. Touch swipes (`input swipe`) and display rotation (`user_rotation=1` -> `1920x1080`) work via ADB. *Not verified by hand in GUI:* multi-touch pinch, physical keyboard/Cmd+V paste, and GUI drag-and-drop APK drop.
- **Audio:** `/proc/asound/cards` detects `0 [I82801AAICH]: ICH - Intel 82801AA-ICH` at IRQ 11. Playing a 440 Hz WAV via Android `VIEW` intent produced real PCM output (`[audio] playback_samples=308016 peak_abs=1478 underruns=12 overruns=0`).
- **APKs tested (installed via `adb install -r` and launched via `am start`):**
  - Simple x86 (`ru.zdevs.zarchiver`): installed and focused.
  - OpenGL ES x86 (`com.niksoftware.snapseed`): installed and focused.
  - Multi-ABI (`com.whatsapp`, includes `x86_64`): installed and focused (`EULA`).
  - WebView / Browser (`com.android.webview` + `org.eu.droid_ng.jellyfish`): `VIEW https://example.com` launched and focused.
- **ABI & ARM translator:** `ro.product.cpu.abilist` = `x86_64,arm64-v8a,x86,armeabi-v7a,armeabi`. BlissOS 16.9.7 ships Google's proprietary **`libndk_translation.so` v0.2.3** (`ro.dalvik.vm.native.bridge=libndk_translation.so`), not open-source AOSP code. Redistributing it in a bundled image would carry proprietary licensing risk.

### 5. Performance & Snapshots (`--ram 4G --cpus 4 --gpu virgl`)
- **Idle CPU / RAM:** `2.8%`–`34.3%` CPU (4 vCPUs), `~4.85 GiB` RSS (`~5.09M` KiB). (Note: Android's default screen-off timeout puts the guest into idle sleep after ~30–60s unless `svc power stayon true` is set.)
- **Settings scroll jank (5-run median, `dumpsys gfxinfo com.android.settings`):**
  - Runs 1–5 jank: `5.17%`, `0.00%`, `0.00%`, `0.00%`, `0.85%` -> **Median: 0.00% jank**, **p50 = 5ms**, **p90 = 8ms**, **p95 = 9ms**, **p99 = 12ms**.
- **Snapshots with `--ram 4G` & `--gpu virgl` (Phase 8b prototype):**
  - Launch with [`scripts/run-bliss.sh`](../scripts/run-bliss.sh) (`--gpu virgl --ram 4G --cpus 4 --transport pci`, `HWC=drm_minigbm GRALLOC=minigbm_arcvm video=1080x1920 NO_SUSPEND=1 SETUPWIZARD=0`; `--gpu software` refused).
  - **VirGL resource cap:** `MAX_RESOURCE_BYTES` raised to `2 GiB` (`MAX_RESOURCES = 8192`) so Android 13's `BootAnimation` + `Wallpaper` + `SystemUI` surfaces do not OOM after boot.
  - **Snapshot sizes & timings (`4 GiB` RAM):** Raw (`4.0 GiB` disk usage; `7.59s` save, `0.57s` pre-run restore, `~6.0s` to first live VirGL frame); `--zstd` (`1.8 GiB` disk usage / `1.5 GiB` `ram.zst`; `35.14s` save, `11.99s` pre-run restore). Note: `echo 3 > /proc/sys/vm/drop_caches` returns `Permission denied` for non-root `adb shell` on BlissOS (`--no-drop-caches` skips the call).
  - **Limits:** Automatic `surfaceflinger` recovery over ADB restarts `zygote`, so open apps restart rather than preserving in-memory surfaces. BlissOS 16.9.7 ships third-party `libndk_translation.so` v0.2.3 (not bundled by Amulator).

### 6. Go / No-Go Decision
**Decision: NO-GO for replacing Android-x86 9 as the default image right now (GO as an opt-in experimental target with `--gpu virgl`).**

**Main blockers to making BlissOS 16.9.7 the default:**
1. **No software GPU fallback:** Requires `--gpu virgl` (no SwiftShader/llvmpipe EGL in the image), so headless/CI or VirGL-disabled environments cannot render UI, and VirGL snapshot/restore is unsupported.
2. **Minimum RAM > 3 GiB:** Requires 4 GiB RAM (split-RAM layout), doubling host memory footprint (`~4.9 GiB` RSS vs ~2 GiB for Android-x86 9).
3. **Proprietary `libndk_translation.so`:** Bundling/mirroring the image carries Google binary licensing concerns if ARM translation is included.
4. **Boot-screen sleep / `BootAnimation` VirGL noise:** Emits repeated `vrend_` context errors during `BootAnimation`, and Android's default screen timeout puts the VM into sleep (`total=2/s` exits) unless kept awake.

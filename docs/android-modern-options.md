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

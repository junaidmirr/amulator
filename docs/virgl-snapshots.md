# VirGL Snapshots Design (`--gpu virgl`)

Design study for **Phase 8b, Item 2**: saving and restoring Amulator snapshots when `--gpu virgl` is active (used by BlissOS 16.9.7 FOSS and accelerated Android-x86 9).

---

## 1. Host-Side GPU State vs. Guest Beliefs After Restore

### Host-Side State (`amulator-virtio` + `amulator-gpu3d` + `virglrenderer`)
When `--gpu virgl` is running, GPU state is split across three layers on the host:

1. **`VirtioGpu` (`crates/amulator-virtio/src/gpu.rs`):**
   - Display geometry (`width`, `height`, `scanout_resource`, `scanout_rect`).
   - Pending fences (`pending_fences: Vec<PendingFence>`), control/cursor virtqueue rings.
2. **`VirglService` / `RenderState` (`crates/amulator-gpu3d/src/lib.rs`):**
   - Active context IDs (`contexts: HashSet<u32>`).
   - Active 3D resources (`resources: HashMap<u32, ResourceState>` with `width`, `height`, `format`, `bytes`, and guest-backed `iovecs: Option<Box<[libc::iovec]>>` pointing into host virtual addresses of guest RAM).
   - ANGLE/Metal (`AngleMetalBackend`) or CGL (`CglBackend`) native GL contexts and `IOSurface` scanout target.
3. **Inside `libvirglrenderer` (`target/virglrenderer-dist/include/virgl/virglrenderer.h`):**
   - `virgl_renderer_context_create` / `virgl_renderer_submit_cmd`: Gallium/VirGL3D internal context objects, compiled GLSL/TGSI shaders, vertex arrays, sampler views, blend/rasterizer/DSA state, FBOs, textures, buffers, and in-flight GPU fences.
   - **API gap:** `target/virglrenderer-dist/include/virgl/virglrenderer.h` has **no** state-serialization or export/import API (only `virgl_renderer_init`, `reset`, `cleanup`, resource/context/transfer/submit/fence calls).

### Industry Precedent (QEMU, crosvm, `virglrenderer`)
- **QEMU (`virtio-gpu-gl`):** Uses `VMState` for device migration/snapshots, but upstream QEMU **does not** serialize active `virglrenderer` host 3D contexts; migrating/snapshotting an active 3D VirGL guest fails or corrupts contexts because host GL/Vulkan drivers do not expose internal GPU state for export/import.
- **crosvm:** Supports experimental CBOR snapshots for VCPUs, guest memory, and structural VirtIO device state, but active `virglrenderer` / `rutabaga_gfx` 3D context serialization is generally unsupported; guest graphics stacks must re-initialize their contexts on restore.

### What the Guest Believes After RAM + CPU Restore
After Amulator restores guest RAM (`ram.bin` / `ram.zst`) and vCPU registers:
- **Guest kernel (`virtio_gpu` DRM driver):** Believes all `ctx_id`s, `resource_id`s, `attach_backing` SG tables, and fence sequence numbers from before save still exist on the host.
- **Guest userspace (`minigbm_arcvm`, Mesa `virgl_dri.so`, `hwcomposer`, `SurfaceFlinger`, Android apps):** Holds open DRM PRIME / GEM handles, EGL contexts, shaders, and gralloc buffers referencing those `resource_id`s and `ctx_id`s.
- **Mismatch if host `virglrenderer` is fresh:** Any `SUBMIT_3D`, `TRANSFER_TO_HOST_3D`, `RESOURCE_ATTACH_BACKING`, or `SET_SCANOUT` from the guest fails on the host with `Illegal context` / `Illegal resource` / `Illegal handle` unless either the host state is rebuilt or the guest re-creates its contexts and resources.

---

## 2. Option Evaluation

| Option | Mechanism | Cost (Code / Complexity) | Risk | Effort Estimate |
| --- | --- | --- | --- | --- |
| **A. Destroy VirGL at save; force guest rebuild on restore** | On save: flush fences, `virgl_renderer_reset()` (or save 2D scanout pixels only). On restore: `VirtioGpu` starts with empty VirGL state and forces guest rebuild via display hotplug (`VIRTIO_GPU_EVENT_DISPLAY`) or restarting `surfaceflinger` / `composer` (e.g. via ADB/guest hook). | **Low** (~150–250 LOC in `gpu.rs` + `gpu3d` reset/save scanout). | **High for pure hotplug:** A DRM hotplug event (`VIRTIO_GPU_EVENT_DISPLAY`) only makes `hwcomposer`/`SurfaceFlinger` re-query modes and re-create scanout; existing Mesa `virgl` contexts in `SurfaceFlinger` and running apps still hold dead `ctx_id`/`resource_id` handles unless `surfaceflinger` + `zygote`/apps (or `hwcomposer`) restart, or `virtio_gpu` rejects commands with a reset. | **1–2 days** (with SF/composer restart); **3–5 days** if trying to keep apps alive. |
| **B. Placeholder frame at restore + switch to live VirGL after guest stack restarts** | Save the last rendered scanout framebuffer (CPU readback / `readback_scanout_xrgb` at save) into the snapshot. On restore: immediately display the placeholder 2D scanout frame (screen alive in <1s), allow `VirtioGpu` to drop/fail stale pre-restore `ctx_id`/`res_id` safely without crashing, and restart `surfaceflinger` + `vendor.hwcomposer-2-4` (or `zygote`) so the guest allocates fresh VirGL contexts & resources and takes over live scanout. | **Low–Medium** (~200–350 LOC). | **Medium:** Requires restarting `SurfaceFlinger` / `composer` (which briefly resets Android's UI / kills foreground app surfaces unless `zygote` is restarted too, or apps handle `SurfaceDestroyed` cleanly via Activity lifecycle). Needs clean separation of pre-restore vs post-restore `ctx_id`/`res_id` or `virgl_renderer_reset()`. | **1–2 days** |
| **C. Record & replay of resource/3D-command stream** | Intercept and log every `CTX_CREATE`, `RESOURCE_CREATE`, `ATTACH_BACKING`, `TRANSFER_TO_HOST_3D`, and `SUBMIT_3D` (or periodically checkpoint/compact live resources + shaders + GL state) into the snapshot, then replay them into a fresh `VirglRenderer` on restore. | **Very High** (~2,000–5,000+ LOC). | **Very High:** Unbounded command log growth over uptime; `TRANSFER_TO_HOST_3D` / `SUBMIT_3D` depend on guest RAM contents at the exact historical moment (which later overwrites clobber); shaders/VBOs/FBOs have complex cross-context dependencies; replay time grows with uptime. | **3–6 weeks** (and still fragile without full state compaction). |
| **D. Snapshot only at a quiet point** | Refuse or defer snapshot save until all VirGL fences retire and no `ctx_id` / 3D resources are active (e.g., screen off or before UI starts). | **Low** (~50–100 LOC). | **High usability limit:** Android keeps `SurfaceFlinger`, `RenderEngine`, and `SystemUI` VirGL contexts + gralloc buffers open *permanently* after boot (even with screen off). A "zero active VirGL contexts" quiet point never occurs at the home screen. | **0.5 days**, but unusable for home-screen snapshots. |

---

## 3. Recommendation for Item 3 Prototype

**Prototype Option B** (placeholder scanout frame on restore + reset VirGL + restart guest graphics stack `composer`/`surfaceflinger`):
- **Why:** Option D never triggers at the home screen; Option C is multi-week and brittle against overwritten guest RAM; pure hotplug in Option A leaves stale `virgl_dri.so` contexts in `SurfaceFlinger`/`RenderEngine`.
- **How Option B works cleanly in Amulator:**
  1. **Save:** Wait for pending fences (`poll()`), read back the active scanout pixels (`readback_scanout_xrgb`) into the `VirtioGpu` snapshot payload along with `width`/`height`.
  2. **Restore:** Load the placeholder scanout frame into `xrgb_scratch` so the macOS window shows the saved home screen immediately (`on_post_restore`), reset `VirglService` (`virgl_renderer_reset` / fresh `VirglService`), and mark pre-restore contexts/resources as stale (returning errors cleanly rather than panicking) while triggering a guest graphics stack restart (`stop` / `start` `surfaceflinger` + `vendor.hwcomposer-2-4` or `zygote` via ADB/serial or guest agent) so Android creates fresh VirGL contexts and resumes live 3D rendering.

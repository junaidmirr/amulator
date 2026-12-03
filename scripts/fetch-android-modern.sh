#!/usr/bin/env bash
set -euo pipefail

# Downloads BlissOS 16.9.7 FOSS (Android 13, x86_64) ISO from SourceForge,
# supports resume (curl -C -), verifies SHA-256 against the pinned value,
# and extracts kernel + initrd.img into target/android-modern/.

OUT_DIR="${1:-./target/android-modern}"
ISO_NAME="Bliss-v16.9.7-x86_64-OFFICIAL-foss-20241011.iso"
ISO_PATH="${OUT_DIR}/${ISO_NAME}"
ISO_URL="https://sourceforge.net/projects/blissos-x86/files/Official/BlissOS16/FOSS/Generic/${ISO_NAME}/download"
EXPECTED_SHA256="735cb962ec6bd92b62eb82a812831a38d79a0dfdf12b7973d2d0f7ab001ba68e"
EXPECTED_BYTES="2342518784"

mkdir -p "${OUT_DIR}"

echo "Target: ${ISO_PATH}"
echo "Download size: ${EXPECTED_BYTES} bytes (~2.18 GiB)"

if [[ -f "${ISO_PATH}" ]]; then
    cur_size="$(stat -f%z "${ISO_PATH}" 2>/dev/null || stat -c%s "${ISO_PATH}")"
    if [[ "${cur_size}" -eq "${EXPECTED_BYTES}" ]]; then
        actual="$(shasum -a 256 "${ISO_PATH}" | awk '{print $1}')"
        if [[ "${actual}" == "${EXPECTED_SHA256}" ]]; then
            echo "${ISO_NAME}: OK (cached)"
        else
            echo "ERROR: ${ISO_NAME} sha256 mismatch: got ${actual}, expected ${EXPECTED_SHA256}" >&2
            exit 1
        fi
    elif [[ "${cur_size}" -gt "${EXPECTED_BYTES}" ]]; then
        echo "ERROR: ${ISO_NAME} is larger than expected (${cur_size} > ${EXPECTED_BYTES}); remove it and retry." >&2
        exit 1
    else
        echo "Resuming partial download (${cur_size}/${EXPECTED_BYTES} bytes)..."
        curl -C - -fL --progress-bar -o "${ISO_PATH}" "${ISO_URL}"
    fi
else
    echo "Downloading ${ISO_NAME}..."
    curl -C - -fL --progress-bar -o "${ISO_PATH}" "${ISO_URL}"
fi

actual="$(shasum -a 256 "${ISO_PATH}" | awk '{print $1}')"
if [[ "${actual}" != "${EXPECTED_SHA256}" ]]; then
    echo "ERROR: ${ISO_NAME} sha256 mismatch: got ${actual}, expected ${EXPECTED_SHA256}" >&2
    exit 1
fi
echo "${ISO_NAME}: SHA-256 OK (${actual})"

if [[ ! -f "${OUT_DIR}/kernel" || ! -f "${OUT_DIR}/initrd.img" ]]; then
    echo "Extracting kernel and initrd.img from ${ISO_NAME}..."
    tar -xf "${ISO_PATH}" -C "${OUT_DIR}" kernel initrd.img
    echo "Extracted ${OUT_DIR}/kernel and ${OUT_DIR}/initrd.img"
fi

# Patch initrd.img idempotently to support NO_SUSPEND=1 on the kernel cmdline.
# When NO_SUSPEND=1 is passed:
#  1) cpu{1..3}/online are made read-only before early_hal so vendor.power-hal-1-0
#     does not hotplug-spin in kernel on screen-off.
#  2) sleep.state=none disables system_suspend's autosuspend loop (preventing
#     KEY_WAKEUP uinput bounce on screen-off).
#  3) /sys/power/state is shadowed by a writable /dev/.power_state ("mem") as
#     belt-and-suspenders so s2idle is never entered.
if ! gzip -dc "${OUT_DIR}/initrd.img" | grep -q "chown root root /dev/uinput" 2>/dev/null; then
    echo "Patching ${OUT_DIR}/initrd.img with NO_SUSPEND=1 + uinput wake-bounce fix..."
    tar -xf "${ISO_PATH}" -C "${OUT_DIR}" initrd.img
    WORK_DIR="$(mktemp -d)"
    INITRD_ABS="$(cd "$(dirname "${OUT_DIR}/initrd.img")" && pwd)/initrd.img"
    trap 'rm -rf "${WORK_DIR}"' EXIT
    gzip -dc "${INITRD_ABS}" | (cd "${WORK_DIR}" && cpio -idmu --quiet)
    python3 - "${WORK_DIR}/init" <<'PY'
import sys
path = sys.argv[1]
with open(path, "r") as f:
    src = f.read()
hook = """
# Amulator: prevent CPU hotplug spin, autosuspend KEY_WAKEUP bounce, and s2idle when NO_SUSPEND=1 is on cmdline
if grep -qw "NO_SUSPEND=1" /proc/cmdline; then
    cat << 'EOF' > /tmp/nosuspend.rc
on early-fs
    chmod 0444 /sys/devices/system/cpu/cpu1/online
    chmod 0444 /sys/devices/system/cpu/cpu2/online
    chmod 0444 /sys/devices/system/cpu/cpu3/online
    chown root root /dev/uinput
    chmod 0600 /dev/uinput
    write /dev/.power_state mem
    chmod 0660 /dev/.power_state
    chown system system /dev/.power_state
    exec - root root -- /system/bin/mount -o bind /dev/.power_state /sys/power/state

on boot
    setprop sleep.state none

service system_suspend /system/bin/hw/android.system.suspend@1.0-service
    class early_hal
    user system
    group system wakelock uhid input
    capabilities BLOCK_SUSPEND
EOF
    mount --bind /tmp/nosuspend.rc /android/system/etc/init/android.system.suspend@1.0-service.rc
fi
"""
target = "exec ${SWITCH:-switch_root} /android /init"
assert target in src, "switch_root line not found in initrd /init"
src = src.replace(target, hook + "\n" + target, 1)
with open(path, "w") as f:
    f.write(src)
PY
    (cd "${WORK_DIR}" && find . | cpio -o -H newc --quiet | gzip -1 > "${INITRD_ABS}.tmp")
    mv "${INITRD_ABS}.tmp" "${INITRD_ABS}"
    echo "Patched ${OUT_DIR}/initrd.img with NO_SUSPEND=1 hook"
fi

#!/usr/bin/env bash
set -euo pipefail

# Launches BlissOS 16.9.7 FOSS (Android 13, x86_64) windowed with --gpu virgl.
# Builds/signs amulator if needed, verifies ISO SHA-256 and NO_SUSPEND=1 initrd,
# creates an 8192 MiB data.img if missing, and forwards extra CLI args.

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "${ROOT}"

prev=""
for arg in "$@"; do
    if [[ "${arg}" == "--gpu=software" ]] || [[ "${prev}" == "--gpu" && "${arg}" == "software" ]]; then
        echo "ERROR: --gpu software is unsupported on BlissOS 16.9.7 FOSS (no SwiftShader/software GLESv2+ in image); use --gpu virgl." >&2
        exit 1
    fi
    prev="${arg}"
done

ASSET_DIR="${ROOT}/target/android-modern"
ISO="${ASSET_DIR}/Bliss-v16.9.7-x86_64-OFFICIAL-foss-20241011.iso"
KERNEL="${ASSET_DIR}/kernel"
INITRD="${ASSET_DIR}/initrd.img"
DATA_IMG="${ASSET_DIR}/data.img"
EXPECTED_SHA256="735cb962ec6bd92b62eb82a812831a38d79a0dfdf12b7973d2d0f7ab001ba68e"
EMU="${ROOT}/target/release/amulator"

if [[ ! -x "${EMU}" || "${BUILD:-0}" == "1" ]]; then
    echo "==> Building release amulator..."
    cargo build --release -p amulator-cli
fi
codesign --entitlements "${ROOT}/entitlements.plist" --force -s - "${EMU}" >/dev/null

if [[ ! -f "${ISO}" || ! -f "${KERNEL}" || ! -f "${INITRD}" ]]; then
    echo "==> Fetching/extracting BlissOS 16.9.7 assets..."
    "${ROOT}/scripts/fetch-android-modern.sh" "${ASSET_DIR}"
fi

actual_sha="$(shasum -a 256 "${ISO}" | awk '{print $1}')"
if [[ "${actual_sha}" != "${EXPECTED_SHA256}" ]]; then
    echo "ERROR: ${ISO} sha256 mismatch: got ${actual_sha}, expected ${EXPECTED_SHA256}" >&2
    exit 1
fi

if ! gzip -dc "${INITRD}" | grep -q "NO_SUSPEND=1" 2>/dev/null; then
    echo "==> Re-patching initrd.img with NO_SUSPEND=1 hook..."
    "${ROOT}/scripts/fetch-android-modern.sh" "${ASSET_DIR}"
fi

if [[ ! -f "${DATA_IMG}" || "${FRESH_DATA:-0}" == "1" ]]; then
    echo "==> Creating 8192 MiB data.img..."
    "${ROOT}/scripts/make-data-disk.sh" "${DATA_IMG}" 8192
fi

CMD=(
    "${EMU}" boot
    --kernel "${KERNEL}"
    --initrd "${INITRD}"
    --disk "${ISO}:ro"
    --disk "${DATA_IMG}"
    --ram 4G
    --cpus 4
    --transport pci
    --gpu virgl
    --forward tcp:5555-:5555
    --cmdline "console=ttyS0 earlyprintk=serial,ttyS0 nokaslr root=/dev/ram0 SRC=/ DATA=/dev/vdb HWC=drm_minigbm GRALLOC=minigbm_arcvm video=1080x1920 NO_SUSPEND=1 SETUPWIZARD=0"
    "$@"
)

echo "==> Running:"
printf '  %q' "${CMD[@]}"
echo
exec "${CMD[@]}"

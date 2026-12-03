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

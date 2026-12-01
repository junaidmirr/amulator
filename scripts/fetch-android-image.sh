#!/usr/bin/env bash
set -euo pipefail

# Downloads Android-x86 9.0-r2 (x86_64) ISO from the official SourceForge mirror,
# verifies its SHA-256 checksum, and extracts `kernel` and `initrd.img`.

OUT_DIR="${1:-./target/android}"
ISO_NAME="android-x86_64-9.0-r2.iso"
ISO_PATH="${OUT_DIR}/${ISO_NAME}"
ISO_URL="https://sourceforge.net/projects/android-x86/files/Release%209.0/${ISO_NAME}/download"
EXPECTED_SHA256="f7eb8fc56f29ad5432335dc054183acf086c539f3990f0b6e9ff58bd6df4604e"

mkdir -p "${OUT_DIR}"

if [[ -f "${ISO_PATH}" ]]; then
    actual="$(shasum -a 256 "${ISO_PATH}" | awk '{print $1}')"
    if [[ "${actual}" == "${EXPECTED_SHA256}" ]]; then
        echo "${ISO_NAME}: OK (cached)"
    else
        echo "${ISO_NAME}: checksum mismatch (${actual}), re-downloading..."
        rm -f "${ISO_PATH}"
    fi
fi

if [[ ! -f "${ISO_PATH}" ]]; then
    echo "Downloading ${ISO_NAME} (~921 MiB)..."
    curl -fL --progress-bar -o "${ISO_PATH}" "${ISO_URL}"
    actual="$(shasum -a 256 "${ISO_PATH}" | awk '{print $1}')"
    if [[ "${actual}" != "${EXPECTED_SHA256}" ]]; then
        echo "ERROR: ${ISO_NAME} sha256 mismatch: got ${actual}, expected ${EXPECTED_SHA256}" >&2
        exit 1
    fi
    echo "${ISO_NAME}: OK (${actual})"
fi

if [[ ! -f "${OUT_DIR}/kernel" || ! -f "${OUT_DIR}/initrd.img" ]]; then
    echo "Extracting kernel and initrd.img from ${ISO_NAME}..."
    tar -xf "${ISO_PATH}" -C "${OUT_DIR}" kernel initrd.img
    echo "Extracted ${OUT_DIR}/kernel and ${OUT_DIR}/initrd.img"
fi

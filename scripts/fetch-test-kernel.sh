#!/usr/bin/env bash
set -euo pipefail

# Downloads Alpine Linux x86_64 vmlinuz-virt and initramfs-virt into target/alpine/
# and verifies their SHA-256 checksums.

OUT_DIR="${1:-./target/alpine}"
BASE_URL="https://dl-cdn.alpinelinux.org/alpine/v3.21/releases/x86_64/netboot"

VMLINUZ_SHA256="65d640f2b04cfe36a714240a966071596b19fa60a0a9652ec76ab3a67993a823"
INITRAMFS_SHA256="c412a2a81a042b0ca1f9bda0b4dd8c1c0073a3cab8c57a15c9efa31dc632367d"

mkdir -p "${OUT_DIR}"

fetch_and_verify() {
    local name="$1"
    local expected="$2"
    local dest="${OUT_DIR}/${name}"

    if [[ -f "${dest}" ]]; then
        local actual
        actual="$(shasum -a 256 "${dest}" | awk '{print $1}')"
        if [[ "${actual}" == "${expected}" ]]; then
            echo "${name}: OK (cached)"
            return 0
        fi
        echo "${name}: checksum mismatch, re-downloading..."
    fi

    curl -fsSL -o "${dest}" "${BASE_URL}/${name}"
    local actual
    actual="$(shasum -a 256 "${dest}" | awk '{print $1}')"
    if [[ "${actual}" != "${expected}" ]]; then
        echo "ERROR: ${name} sha256 mismatch: got ${actual}, expected ${expected}" >&2
        exit 1
    fi
    echo "${name}: OK (${actual})"
}

fetch_and_verify "vmlinuz-virt" "${VMLINUZ_SHA256}"
fetch_and_verify "initramfs-virt" "${INITRAMFS_SHA256}"
echo "NOTE: initramfs-virt has no ext4.ko. For ext4 root disks, run ./scripts/make-test-disk.sh and boot with target/alpine/initramfs-ext4."

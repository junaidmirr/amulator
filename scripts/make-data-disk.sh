#!/usr/bin/env bash
set -euo pipefail

# Creates an ext4 /data disk image (target/android/data.img) without root.
# Seeds persist.adb.tcp.port=5555 and ~/.android/adbkey.pub (if present) for passwordless ADB.

OUT_IMG="${1:-./target/android/data.img}"
SIZE_MB="${2:-2048}"

if command -v mke2fs >/dev/null 2>&1; then
    MKE2FS="mke2fs"
elif command -v brew >/dev/null 2>&1 && [[ -x "$(brew --prefix e2fsprogs)/sbin/mke2fs" ]]; then
    MKE2FS="$(brew --prefix e2fsprogs)/sbin/mke2fs"
else
    echo "ERROR: mke2fs not found. Install it with: brew install e2fsprogs" >&2
    exit 1
fi

STAGING="$(mktemp -d)"
trap 'rm -rf "${STAGING}"' EXIT

mkdir -p "${STAGING}/property" "${STAGING}/misc/adb"
printf '5555' > "${STAGING}/property/persist.adb.tcp.port"
chmod 0600 "${STAGING}/property/persist.adb.tcp.port"
if [[ -f "${HOME}/.android/adbkey.pub" ]]; then
    cp "${HOME}/.android/adbkey.pub" "${STAGING}/misc/adb/adb_keys"
    chmod 0644 "${STAGING}/misc/adb/adb_keys"
fi

MKE2FS_DIR="$(dirname "${MKE2FS}")"
DEBUGFS="${MKE2FS_DIR}/debugfs"

mkdir -p "$(dirname "${OUT_IMG}")"
rm -f "${OUT_IMG}"
dd if=/dev/zero of="${OUT_IMG}" bs=1048576 count=0 seek="${SIZE_MB}" status=none
"${MKE2FS}" -t ext4 -L data -d "${STAGING}" -F -q "${OUT_IMG}"

if [[ -x "${DEBUGFS}" ]]; then
    {
        echo "sif property/persist.adb.tcp.port uid 0"
        echo "sif property/persist.adb.tcp.port gid 0"
        echo "sif property uid 0"
        echo "sif property gid 0"
        if [[ -f "${STAGING}/misc/adb/adb_keys" ]]; then
            echo "sif misc/adb/adb_keys uid 1000"
            echo "sif misc/adb/adb_keys gid 2000"
        fi
    } | "${DEBUGFS}" -w "${OUT_IMG}" >/dev/null 2>&1
fi

echo "Created ext4 /data disk: ${OUT_IMG} (${SIZE_MB} MiB)"

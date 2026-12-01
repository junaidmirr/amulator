#!/usr/bin/env bash
set -euo pipefail

# Creates a blank ext4 /data disk image (target/android/data.img) without root.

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

mkdir -p "$(dirname "${OUT_IMG}")"
rm -f "${OUT_IMG}"
dd if=/dev/zero of="${OUT_IMG}" bs=1048576 count=0 seek="${SIZE_MB}" status=none
"${MKE2FS}" -t ext4 -L data -F -q "${OUT_IMG}"

echo "Created ext4 /data disk: ${OUT_IMG} (${SIZE_MB} MiB)"

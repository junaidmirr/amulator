#!/usr/bin/env bash
set -euo pipefail

# Builds an ext4 Alpine root disk image (target/alpine/disk.img) using
# alpine-minirootfs + e2fsprogs (from Homebrew), without Docker or root.

OUT_IMG="${1:-./target/alpine/disk.img}"
SIZE_MB="${2:-256}"
CACHE_DIR="./target/alpine"
ROOTFS_TAR="${CACHE_DIR}/alpine-minirootfs-3.21.10-x86_64.tar.gz"
ROOTFS_URL="https://dl-cdn.alpinelinux.org/alpine/v3.21/releases/x86_64/alpine-minirootfs-3.21.10-x86_64.tar.gz"
ROOTFS_SHA256="d225c786541b5ae5ba006ef541701d9ecc7e732bd16317c08adfb93212345efa"

if command -v mke2fs >/dev/null 2>&1; then
    MKE2FS="mke2fs"
elif command -v brew >/dev/null 2>&1 && [[ -x "$(brew --prefix e2fsprogs)/sbin/mke2fs" ]]; then
    MKE2FS="$(brew --prefix e2fsprogs)/sbin/mke2fs"
else
    echo "ERROR: mke2fs not found. Install it with: brew install e2fsprogs" >&2
    exit 1
fi

mkdir -p "${CACHE_DIR}" "$(dirname "${OUT_IMG}")"

if [[ -f "${ROOTFS_TAR}" ]]; then
    actual="$(shasum -a 256 "${ROOTFS_TAR}" | awk '{print $1}')"
    if [[ "${actual}" != "${ROOTFS_SHA256}" ]]; then
        rm -f "${ROOTFS_TAR}"
    fi
fi

if [[ ! -f "${ROOTFS_TAR}" ]]; then
    echo "Downloading ${ROOTFS_URL}..."
    curl -fsSL -o "${ROOTFS_TAR}" "${ROOTFS_URL}"
    actual="$(shasum -a 256 "${ROOTFS_TAR}" | awk '{print $1}')"
    if [[ "${actual}" != "${ROOTFS_SHA256}" ]]; then
        echo "ERROR: sha256 mismatch: got ${actual}, expected ${ROOTFS_SHA256}" >&2
        exit 1
    fi
fi

WORK_DIR="$(mktemp -d)"
trap 'rm -rf "${WORK_DIR}"' EXIT

tar -xzf "${ROOTFS_TAR}" -C "${WORK_DIR}"

# Configure serial console login / shell and root fstab.
cat > "${WORK_DIR}/etc/fstab" <<'EOF'
/dev/vda	/	ext4	rw,relatime	0 1
proc		/proc	proc	defaults	0 0
sysfs		/sys	sysfs	defaults	0 0
devtmpfs	/dev	devtmpfs	defaults	0 0
EOF

cat > "${WORK_DIR}/etc/inittab" <<'EOF'
::sysinit:/bin/mount -o remount,rw /
::sysinit:/bin/mount -a
::sysinit:/bin/hostname amulator
ttyS0::respawn:/sbin/getty -n -l /bin/sh 115200 ttyS0 vt100
::ctrlaltdel:/sbin/reboot
::shutdown:/bin/umount -a -r
EOF

# Include af_packet.ko + module metadata in the rootfs so udhcpc works out of the box.
MODLOOP="${CACHE_DIR}/modloop-virt"
if command -v unsquashfs >/dev/null 2>&1; then
    if [[ ! -f "${MODLOOP}" ]]; then
        echo "Downloading modloop-virt..."
        curl -fsSL -o "${MODLOOP}" "https://dl-cdn.alpinelinux.org/alpine/v3.21/releases/x86_64/netboot/modloop-virt"
    fi
    DISK_MOD_DIR="$(mktemp -d)"
    unsquashfs -d "${DISK_MOD_DIR}" -no-xattrs -q "${MODLOOP}" \
        "modules/6.12.115-0-virt/modules.*" \
        "modules/6.12.115-0-virt/kernel/net/packet/af_packet.ko"
    mkdir -p "${WORK_DIR}/lib/modules/6.12.115-0-virt/kernel/net/packet"
    cp "${DISK_MOD_DIR}/modules/6.12.115-0-virt/"modules.* "${WORK_DIR}/lib/modules/6.12.115-0-virt/"
    cp "${DISK_MOD_DIR}/modules/6.12.115-0-virt/kernel/net/packet/af_packet.ko" \
        "${WORK_DIR}/lib/modules/6.12.115-0-virt/kernel/net/packet/"
    rm -rf "${DISK_MOD_DIR}"
fi

# Create raw sparse image and populate ext4 without root/mount.
rm -f "${OUT_IMG}"
dd if=/dev/zero of="${OUT_IMG}" bs=1048576 count=0 seek="${SIZE_MB}" status=none
"${MKE2FS}" -t ext4 -d "${WORK_DIR}" -F -q "${OUT_IMG}"

echo "Created ext4 root disk: ${OUT_IMG} (${SIZE_MB} MiB)"

# Also build target/alpine/initramfs-ext4 with ext4.ko if initramfs-virt & unsquashfs exist.
INITRAMFS_VIRT="${CACHE_DIR}/initramfs-virt"
INITRAMFS_EXT4="${CACHE_DIR}/initramfs-ext4"
MODLOOP="${CACHE_DIR}/modloop-virt"
if [[ -f "${INITRAMFS_VIRT}" ]] && command -v unsquashfs >/dev/null 2>&1; then
    if [[ ! -f "${MODLOOP}" ]]; then
        echo "Downloading modloop-virt..."
        curl -fsSL -o "${MODLOOP}" "https://dl-cdn.alpinelinux.org/alpine/v3.21/releases/x86_64/netboot/modloop-virt"
    fi
    INITRD_DIR="$(mktemp -d)"
    MOD_DIR="$(mktemp -d)"
    trap 'rm -rf "${WORK_DIR}" "${INITRD_DIR}" "${MOD_DIR}"' EXIT
    (cd "${INITRD_DIR}" && gzip -dc "$(cd - >/dev/null && pwd)/${INITRAMFS_VIRT#./}" | cpio -idmu --quiet 2>/dev/null || true)
    # Handle both relative and absolute INITRAMFS_VIRT
    rm -rf "${INITRD_DIR}" && mkdir -p "${INITRD_DIR}"
    gzip -dc "${INITRAMFS_VIRT}" | (cd "${INITRD_DIR}" && cpio -idmu --quiet 2>/dev/null)
    unsquashfs -d "${MOD_DIR}" -no-xattrs -q "${MODLOOP}" \
        "modules/6.12.115-0-virt/modules.*" \
        "modules/6.12.115-0-virt/kernel/fs/ext4" \
        "modules/6.12.115-0-virt/kernel/fs/jbd2" \
        "modules/6.12.115-0-virt/kernel/fs/mbcache.ko" \
        "modules/6.12.115-0-virt/kernel/lib/crc16.ko"
    cp -R "${MOD_DIR}/modules/6.12.115-0-virt/kernel/fs/ext4" "${INITRD_DIR}/lib/modules/6.12.115-0-virt/kernel/fs/"
    cp -R "${MOD_DIR}/modules/6.12.115-0-virt/kernel/fs/jbd2" "${INITRD_DIR}/lib/modules/6.12.115-0-virt/kernel/fs/"
    cp "${MOD_DIR}/modules/6.12.115-0-virt/kernel/fs/mbcache.ko" "${INITRD_DIR}/lib/modules/6.12.115-0-virt/kernel/fs/"
    mkdir -p "${INITRD_DIR}/lib/modules/6.12.115-0-virt/kernel/lib"
    cp "${MOD_DIR}/modules/6.12.115-0-virt/kernel/lib/crc16.ko" "${INITRD_DIR}/lib/modules/6.12.115-0-virt/kernel/lib/"
    cp "${MOD_DIR}/modules/6.12.115-0-virt/"modules.* "${INITRD_DIR}/lib/modules/6.12.115-0-virt/"
    (cd "${INITRD_DIR}" && find . | cpio -o -H newc --quiet | gzip -1) > "${INITRAMFS_EXT4}"
    echo "Created ext4-enabled initramfs: ${INITRAMFS_EXT4}"
    echo "WARNING: Use --initrd ${INITRAMFS_EXT4} (not initramfs-virt) when booting ext4 root disks."
fi

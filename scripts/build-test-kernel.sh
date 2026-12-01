#!/usr/bin/env bash
set -euo pipefail

# Builds a tiny x86_64 Linux bzImage + busybox initrd that prints "amulator-boot-ok"
# to ttyS0 and powers off. Requires Docker (with x86_64/linux platform support) or Linux.

OUT_DIR="${1:-./target/test-kernel}"
mkdir -p "${OUT_DIR}"

if ! command -v docker >/dev/null 2>&1; then
    echo "Docker is required on macOS to cross-build the x86_64 Linux test kernel." >&2
    exit 1
fi

docker run --rm --platform linux/amd64 -v "$(cd "${OUT_DIR}" && pwd):/out" ubuntu:24.04 bash -c '
set -euo pipefail
apt-get update && apt-get install -y --no-install-recommends \
    build-essential bc bison flex libelf-dev libssl-dev cpio curl xz-utils busybox-static ca-certificates

KVER=6.6.60
curl -fsSL "https://cdn.kernel.org/pub/linux/kernel/v6.x/linux-${KVER}.tar.xz" | tar -xJ
cd "linux-${KVER}"

make x86_64_defconfig
./scripts/config --enable SERIAL_8250 --enable SERIAL_8250_CONSOLE \
    --enable EARLY_PRINTK --enable BLK_DEV_INITRD --enable RD_GZIP \
    --disable SOUND --disable USB_SUPPORT --disable DRM --disable WIRELESS
make olddefconfig
make -j"$(nproc)" bzImage
cp arch/x86/boot/bzImage /out/bzImage

mkdir -p /tmp/initrd/{bin,dev,proc,sys}
cp /bin/busybox /tmp/initrd/bin/busybox
for cmd in sh mount echo poweroff; do
    ln -sf busybox "/tmp/initrd/bin/${cmd}"
done
cat << "INIT" > /tmp/initrd/init
#!/bin/sh
mount -t proc proc /proc
mount -t sysfs sysfs /sys
echo "amulator-boot-ok" > /dev/ttyS0
poweroff -f
INIT
chmod +x /tmp/initrd/init
(cd /tmp/initrd && find . | cpio -o -H newc | gzip > /out/initrd.img)
'

echo "Built ${OUT_DIR}/bzImage and ${OUT_DIR}/initrd.img"

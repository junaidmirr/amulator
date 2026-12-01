# Testing Alpine Linux with QEMU + HVF

`qemu-system-x86_64` was not installed on the development host (`which qemu-system-x86_64` returned not found).
On a macOS Intel host with QEMU installed (`brew install qemu`), the reference command to boot the same Alpine Linux kernel and initramfs using Apple's `Hypervisor.framework` is:

```bash
./scripts/fetch-test-kernel.sh

qemu-system-x86_64 \
  -accel hvf \
  -cpu host \
  -m 256M \
  -nographic \
  -kernel target/alpine/vmlinuz-virt \
  -initrd target/alpine/initramfs-virt \
  -append "console=ttyS0 earlyprintk=serial,ttyS0 nokaslr"
```

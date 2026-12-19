#!/bin/sh
# Boot the built disk image with the host's QEMU: KVM, OVMF, user networking and SSH forwarded on
# 127.0.0.1 only. It boots a copy, so the built image stays clean; --fresh makes a new copy.
# With DEMO_CONSOLE set, the serial console goes to that file instead of the terminal.
set -eu

cache=${DEMO_CACHE:-$HOME/.cache/linux-update-demo}
deploy=$cache/yocto/build/tmp/deploy/images/qemux86-64
run=$cache/run
port=${DEMO_SSH_PORT:-2222}
ovmf=${DEMO_OVMF_DIR:-/usr/share/edk2/x64}

mkdir -p "$run"
if [ "${1:-}" = "--fresh" ] || [ ! -e "$run/disk.wic" ]; then
  cp --sparse=always "$(readlink -f "$deploy/core-image-minimal-qemux86-64.rootfs.wic")" \
    "$run/disk.wic"
  cp "$ovmf/OVMF_VARS.4m.fd" "$run/OVMF_VARS.4m.fd"
fi

if [ -n "${DEMO_CONSOLE:-}" ]; then
  set -- -display none -monitor none -serial file:"$DEMO_CONSOLE"
else
  set -- -nographic
fi

# The GRUB config names the root slots /dev/sda4 and /dev/sda5, so the disk sits on SCSI
exec qemu-system-x86_64 \
  -name update-demo \
  -pidfile "$run/qemu.pid" \
  -machine q35,accel=kvm \
  -cpu host \
  -smp 2 \
  -m 1024 \
  -drive if=pflash,format=raw,readonly=on,file="$ovmf/OVMF_CODE.4m.fd" \
  -drive if=pflash,format=raw,file="$run/OVMF_VARS.4m.fd" \
  -device virtio-scsi-pci,id=scsi \
  -drive if=none,id=hd,format=raw,file="$run/disk.wic" \
  -device scsi-hd,drive=hd \
  -netdev user,id=net0,hostfwd=tcp:127.0.0.1:"$port"-:22 \
  -device virtio-net-pci,netdev=net0 \
  "$@"

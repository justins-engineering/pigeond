#!/bin/sh
# Boot the factory disk image (version 1.0) with the host's QEMU: KVM, OVMF, user networking and
# SSH forwarded on 127.0.0.1 only. It boots a copy, so the built image stays clean; --fresh makes
# a new copy. With DEMO_CONSOLE set, the serial console goes to that file instead of the
# terminal. DEMO_DISK names another disk image to copy.
#
# The guest reaches one place outside itself: 10.0.2.2:8787, forwarded to the dev stack on the
# host's 127.0.0.1:8787 (DEMO_API_PORT). Everything else it sends is dropped (restrict=on), so
# nothing in the image can reach the internet, production included. socat's own messages go to
# /dev/null, since QEMU would hand them to the guest as the reply.
set -eu

cache=${DEMO_CACHE:-$HOME/.cache/linux-update-demo}
disk=${DEMO_DISK:-$cache/yocto/out/1.0/core-image-minimal-qemux86-64.rootfs.wic}
run=$cache/run
port=${DEMO_SSH_PORT:-2222}
api=${DEMO_API_PORT:-8787}
ovmf=${DEMO_OVMF_DIR:-/usr/share/edk2/x64}

mkdir -p "$run"
if [ "${1:-}" = "--fresh" ] || [ ! -e "$run/disk.wic" ]; then
  cp --sparse=always "$(readlink -f "$disk")" "$run/disk.wic"
  cp "$ovmf/OVMF_VARS.4m.fd" "$run/OVMF_VARS.4m.fd"
fi

if [ -n "${DEMO_CONSOLE:-}" ]; then
  set -- -display none -monitor none -serial file:"$DEMO_CONSOLE"
else
  set -- -nographic
fi

net="user,id=net0,restrict=on,hostfwd=tcp:127.0.0.1:$port-:22"
net="$net,guestfwd=tcp:10.0.2.2:8787-cmd:socat -lf /dev/null - TCP:127.0.0.1:$api"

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
  -netdev "$net" \
  -device virtio-net-pci,netdev=net0 \
  "$@"

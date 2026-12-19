# Update demo image

A [Yocto](https://www.yoctoproject.org/) Wrynose image for an emulated x86-64 device that updates
with [RAUC](https://rauc.io/): UEFI and GRUB, root slots A and B, a shared `/data` partition. It
is a local demo image: root logs in only with a demo SSH key, over a port QEMU forwards on
127.0.0.1, and bundles are signed by a throwaway demo CA.

## Needs

- docker, with the user in the `docker` group
- `qemu-system-x86_64` with KVM, and OVMF in `/usr/share/edk2/x64` (or set `DEMO_OVMF_DIR`)
- about 20 GB under `~/.cache/linux-update-demo` (or set `DEMO_CACHE`)

## Build

1. Make the demo CA and SSH key pair (once):

   ```bash
   ./make-keys.sh
   ```

2. Build the image and the bundle. This runs detached in a plain container named
   `update-demo-yocto` and prints its log and exit marker. The first build takes about 40
   minutes and fetches about 8 GB.

   ```bash
   ./build.sh
   tail -f ~/.cache/linux-update-demo/yocto/logs/build-*.log
   cat ~/.cache/linux-update-demo/yocto/logs/build-*.exit
   ```

Layers are pinned in `layers.txt`. Output lands in
`~/.cache/linux-update-demo/yocto/build/tmp/deploy/images/qemux86-64/`: the disk image
`core-image-minimal-qemux86-64.rootfs.wic` and the bundle `qemu-demo-bundle-qemux86-64.raucb`.

## Run

```bash
./run-qemu.sh --fresh                                       # a new copy of the built disk
DEMO_CONSOLE=console.log ./run-qemu.sh                      # serial console to a file
./ssh.sh rauc status
```

QEMU writes its pid to `~/.cache/linux-update-demo/run/qemu.pid`.

## Update by hand

```bash
./ssh.sh rauc status mark-good                              # mark the factory slot A good
./ssh.sh 'cat > /data/bundle.raucb' < ~/.cache/linux-update-demo/yocto/build/tmp/deploy/images/qemux86-64/qemu-demo-bundle-qemux86-64.raucb
./ssh.sh rauc install /data/bundle.raucb
./ssh.sh systemctl reboot                                   # boots slot B
./ssh.sh rauc status mark-good                              # keep B
```

`rauc-mark-good` is left out of the image, so nothing marks a boot good by itself. GRUB gives a
slot one try per boot:

- A boot that is not marked good falls back to the other slot at the next reboot, even when the
  slot was marked good on an earlier boot. Mark good on every boot.
- When neither slot is marked good for its last boot, GRUB boots the rescue partition and clears
  both try flags, so the boot after that tries the first slot in `ORDER` again, bad or not.
  After a fallback, mark the running slot good and the other bad:
  `rauc status mark-good booted && rauc status mark-bad other`.

## Add a recipe

Put the recipe in `meta-update-demo/recipes-*/` (or add a layer of this repository to
`BBLAYERS` in `container-build.sh` as `$src/../../<layer>`; the repository is mounted
read-only), add the package to `IMAGE_INSTALL:append` in `conf/local.conf`, then run
`./build.sh` again. A rebuild that only remakes the root file system and the disk image takes
about a minute; the bundle picks up the same root file system.

## Sizes

Root slots are 320M (the image uses 169M) and `/data` is 256M (a bundle is about 59 MiB), both
set in `meta-update-demo/files/wic/update-demo-grub-efi.wks`.

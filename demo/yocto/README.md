# Update demo image

A [Yocto](https://www.yoctoproject.org/) Wrynose image for an emulated x86-64 device that updates
with [RAUC](https://rauc.io/): UEFI and GRUB, root slots A and B, a shared `/data` partition. It
is a local demo image: root logs in only with a demo SSH key, over a port QEMU forwards on
127.0.0.1, and bundles are signed by a throwaway demo CA.

## Needs

- docker, with the user in the `docker` group
- `qemu-system-x86_64` with KVM and libslirp 4.9.4 or newer
- OVMF as `OVMF_CODE.4m.fd` and `OVMF_VARS.4m.fd` in `/usr/share/edk2/x64` (or set
  `DEMO_OVMF_DIR` to a folder that holds both under those names)
- `socat`, which carries the guest's one connection to the dev stack
- rustup with the `x86_64-unknown-linux-musl` target, and clang, for `build-pigeond.sh`
- about 20 GB under `~/.cache/linux-update-demo` (or set `DEMO_CACHE`, and read that folder for
  every `~/.cache/linux-update-demo` path below)

An older libslirp does not forward to `10.0.2.2`, the address the guest uses for the host, and
QEMU exits at start with `Conflicting/invalid host:port in guest forwarding rule`.

## Build

1. Make the demo CA and SSH key pair (once):

   ```bash
   ./make-keys.sh
   ```

2. Build the pigeond the image carries: a static debug build of one commit, because the demo
   talks plain http to the local dev stack and a release build refuses `--dev`. The commit must
   have firmware updates (the `update_dir` config key). An older pigeond refuses the image's
   config and never starts, and the image is of no use without it.

   ```bash
   ./build-pigeond.sh <commit>
   ```

3. Build each version. This runs detached in a plain container named `update-demo-yocto` and
   prints its log and exit marker. The first build takes about 40 minutes and fetches about
   8 GB; each later one about a minute. 1.0 is the factory disk, 1.1 the good bundle and 1.2
   the bundle that is broken on purpose.

   ```bash
   DEMO_VERSION=1.0 ./build.sh
   tail -f ~/.cache/linux-update-demo/yocto/logs/build-*.log
   cat ~/.cache/linux-update-demo/yocto/logs/build-*.exit
   DEMO_VERSION=1.1 ./build.sh    # after the first one ends
   DEMO_VERSION=1.2 ./build.sh
   ```

Layers are pinned in `layers.txt`. Each version's disk image
`core-image-minimal-qemux86-64.rootfs.wic` and bundle `qemu-demo-bundle-qemux86-64.raucb` are
kept in `~/.cache/linux-update-demo/yocto/out/<version>/`.

## Run

```bash
./run-qemu.sh --fresh       # a new copy of the 1.0 disk, console in this terminal
./ssh.sh rauc status        # from a second terminal
```

Without `--fresh` it boots the disk as the last run left it. To keep the console in a file and
out of the terminal, set `DEMO_CONSOLE`:

```bash
DEMO_CONSOLE=~/.cache/linux-update-demo/run/console.log ./run-qemu.sh --fresh
```

QEMU writes its pid to `~/.cache/linux-update-demo/run/qemu.pid`. The guest reaches only the dev
stack, as `http://10.0.2.2:8787`, forwarded to `127.0.0.1:8787` on the host; QEMU drops
everything else it sends. The console prompt and a login name the image's version.

## Update demo

The image runs [pigeond](../../README.md) unprivileged with root units beside it
(`meta-update-demo/recipes-core/update-demo-root/`):

- `update-demo-install.path` runs the installer when pigeond writes
  `/data/pigeond/install-request`. It installs `/data/pigeond/bundle.raucb` with RAUC, whatever
  the request names, writes `install-result` and reboots. RAUC's signature check against the
  demo CA is what allows an install. A request is refused as `bad_request` unless it holds a
  version pigeond would take, written without spaces as `"version":"1.1"`. The installer takes
  one only on a slot the gate has marked good in this boot and root's record names good, with
  no slot on trial. It waits up to 10 s for the gate to get there and refuses any other as
  `not_settled`. pigeond may put anything at a name in its folder, so the installer never opens
  or writes a file there by path: it moves the bundle into its own folder and refuses it unless
  it is a regular file pigeond made, and hands the result over by rename.
- `update-demo-gate.service` keeps the booted slot or sends the device back. A slot is on trial
  when root's record of an install names it: it waits 90 s (`GATE_WAIT_SECS`) for pigeond to
  check in from it; without that, the gate reboots and GRUB returns to the slot it came from,
  which the gate then marks good and the other bad. A slot that checks in but cannot be
  recorded good, as when pigeond has filled `/data`, is marked bad and left the same way. Any
  other slot is marked good at once on every boot, with or without a network. That includes a
  slot GRUB fell back to because the recorded one missed its mark.
- `update-demo-boot.service` removes a request left from before a boot, so an install a power
  cut stopped is never run twice, and makes the folders on `/data`. It keeps the trial record
  of such an install: if RAUC had already switched slots, the new one still has to check in.

Root keeps its record in `/data/update/` (`good`, `trial`, `history`, `rescued`). pigeond's
endpoint and token are put in `/data/identity/` at provisioning, never into an image or bundle,
so one image serves every device. Only root can change that folder; pigeond reads it and owns
only `/data/pigeond/`. pigeond polls every 5 s.

RAUC's own bus policy lets any user install a bundle or mark a slot. The image adds one that
allows only root (`update-demo-rauc.conf`) and hides the system bus from pigeond, so the
installer is pigeond's only way to an install.

Bundle 1.2 is broken on purpose, in the plainest way: its pigeond unit has a start step that
always fails (`update-demo-broken.conf`), so pigeond never starts, never checks in, and the gate
sends the device back to 1.1.

Bundles carry the root file system only. The EFI partition holds GRUB and its config, which no
demo version changes, so an update never rewrites the bootloader.

The steps need a PidgeIoT backend the guest can reach:

- dovecote on the host's `127.0.0.1:8787`, as PidgeIoT's local dev stack runs it;
- a firmware upload cap (`capsules::MAX_FIRMWARE_BYTES`) of at least the bundle's size;
- a flock, and a pigeon in it with board `qemux86-64`;
- the pigeon's guest endpoint, `http://10.0.2.2:8787/device/pigeons/<pigeon_id>`, as
  `GUEST_ENDPOINT=...` in `~/.cache/linux-update-demo/devstack/device.env`, and its device
  token alone in `device-token` beside it, both 0600, which `provision.sh` takes by default.

1. Boot a fresh factory disk: `./run-qemu.sh --fresh`.
2. Provision it over the SSH forward. Neither the endpoint nor the token is printed:

   ```bash
   ./provision.sh                        # the two files above
   ./provision.sh ENV_FILE TOKEN_FILE    # or two others
   ```

   pigeond starts once the token lands, and its telemetry reads `fw_version` `unknown` a few
   seconds later.
3. Upload `out/1.1/qemu-demo-bundle-qemux86-64.raucb` as version 1.1 for board `qemux86-64`,
   then assign it to the pigeon with the `size` and `sha256` the upload answers. The upload
   needs a `Content-Length`, which `curl --data-binary` sends. Both calls are in PidgeIoT's
   `docs/api.md`:

   ```bash
   curl -s -X POST 'http://127.0.0.1:8787/flocks/<flock_id>/firmware?version=1.1&board=qemux86-64' \
     -H 'Cookie: ory_kratos_session=<session_token>' \
     --data-binary @"$HOME/.cache/linux-update-demo/yocto/out/1.1/qemu-demo-bundle-qemux86-64.raucb"
   curl -s -X PUT http://127.0.0.1:8787/pigeons/<pigeon_id>/shadow \
     -H 'Cookie: ory_kratos_session=<session_token>' \
     -H 'Content-Type: application/json' \
     -d '{"target_config":{"firmware":{"version":"1.1","size":<size>,"sha256":"<sha256>"}}}'
   ```

   pigeond downloads it, the installer installs it to the other slot and reboots, pigeond
   checks in and the gate keeps the slot. The shadow reads `current_version` equal to
   `target_version`, with `current_config.firmware` naming 1.1. About 25 s from the assign.
4. Upload and assign `out/1.2/...` as 1.2 the same way. The device installs it, boots it,
   nothing checks in, and after the gate's wait it is back on 1.1. `current_version` stays
   below the target and telemetry reads `update_state` `rolled_back`; 1.2 is not tried again
   under that target. About 2 minutes from the assign, 90 s of it the gate's wait.

## Update by hand

With no backend, ask the installer as pigeond would, from a slot that has passed: the bundle
first, then the request by rename, so the installer never sees half of it. Once the device has
rebooted into the other slot, check in for it within the gate's 90 s, or let the wait run out to
see it go back:

```bash
./ssh.sh "su -s /bin/sh pigeond -c 'cat > /data/pigeond/bundle.raucb'" < ~/.cache/linux-update-demo/yocto/out/1.1/qemu-demo-bundle-qemux86-64.raucb
./ssh.sh "echo '{\"version\":\"1.1\"}' | su -s /bin/sh pigeond -c 'cat > /data/pigeond/r.tmp && mv /data/pigeond/r.tmp /data/pigeond/install-request'"
./ssh.sh 'mkdir -p /run/pigeond && touch /run/pigeond/checked-in'
```

`rauc-mark-good` is left out of the image, so only the gate marks a boot good. GRUB gives a
slot one try per boot:

- A boot that is not marked good falls back to the other slot at the next reboot, even when the
  slot was marked good on an earlier boot. The gate marks good on every boot.
- When neither slot is marked good for its last boot, GRUB boots the rescue partition and clears
  the try flag of every slot RAUC has not marked bad, so the boot after that tries the first of
  those in `ORDER` again. The gate reboots once from the rescue system. If that ends on the
  rescue system again, with no slot marked good in between, the device stays there until
  someone steps in. Removing `/data/update/rescued` gives the gate its one reboot back.

## Add a recipe

Put the recipe in `meta-update-demo/recipes-*/` (or add a layer of this repository to
`BBLAYERS` in `container-build.sh` as `$src/../../<layer>`; the repository is mounted
read-only), add the package to `IMAGE_INSTALL:append` in `conf/local.conf`, then run
`./build.sh` again. A rebuild that only remakes the root file system and the disk image takes
about a minute; the bundle picks up the same root file system.

## Sizes

Root slots are 320M and `/data` is 256M, both set in
`meta-update-demo/files/wic/update-demo-grub-efi.wks`. A bundle is about 51 MiB (53,680,348
bytes), which the backend's upload cap has to cover. The image leaves out kernel modules: the
drivers this machine needs are built into its kernel.

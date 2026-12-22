# meta-pidgeond

A Yocto layer that installs `pigeond`, the PidgeIoT device client, as a prebuilt static musl
binary. The image build needs no Rust toolchain and no network beyond fetching one tarball, and
the binary does not care which libc the image carries. Prebuilt for x86-64 and ARMv7-A (VFPv3,
hard float), which also covers the `armv7ve` tunes (Cortex-A7, A15); the recipe skips itself on
any other machine.

Built under BitBake only on Wrynose (Yocto 6.0), the release the update demo pins, and only with
two overrides from the demo's bbappend, because Wrynose refuses the recipe's own `UNPACKDIR`:

```
UNPACKDIR = "${WORKDIR}/sources"
LIC_FILES_CHKSUM = "file://${UNPACKDIR}/LICENSE;md5=eb1e647870add0502f8f010b19de32af"
```

No other release named in `conf/layer.conf` has been built.

## Use

```sh
bitbake-layers add-layer /path/to/pigeond/meta-pidgeond
echo 'IMAGE_INSTALL:append = " pigeond"' >> conf/local.conf
```

The recipe takes the release tarball from `recipes-connectivity/pigeond/files/dist/` by default.
Put the output of `scripts/build-static.sh` there, or fetch from a release host:

```
PIGEOND_RELEASE_URI = "https://<release host>/pigeond"
PIGEOND_SHA256 = "<the .sha256 the build script wrote for this machine's tarball>"
```

## What it installs

| Path | Mode | |
|---|---|---|
| `/usr/bin/pigeond` | 0755 | the binary |
| `${systemd_system_unitdir}/pigeond.service` | 0644 | enabled; starts once a token exists |
| `${systemd_system_unitdir}/pigeond-token.path` | 0644 | enabled; restarts the daemon on a new token |
| `${systemd_system_unitdir}/pigeond-token.service` | 0644 | what the path unit runs |
| `/etc/pigeond/` | 0750 root:pigeond | |
| `/etc/pigeond/pigeond.toml` | 0644 | template, a conffile |

and the system user and group `pigeond` (the `useradd` class). The state file lives in
`/var/lib/pigeond/`, made by the unit's `StateDirectory=`, or in `update_dir` when that is set.

## Provisioning a sign

The image never holds a token. Per sign, write the pigeon's endpoint into
`/etc/pigeond/pigeond.toml`, then its token into `/etc/pigeond/token`:

```sh
install -m 0640 -o root -g pigeond token /etc/pigeond/token
```

Writing the token starts the daemon through `pigeond-token.path`, and replacing it later (a
refreshed token) restarts it the same way; the unit reads a copy of the token made at service
start, so nothing short of a restart picks up a new one.

Then add the sign software's own unit to `After=` in the service (a drop-in works), and the
Redis socket's group to `SupplementaryGroups=` if the socket is not world-writable.

An A/B image that takes firmware updates replaces `/etc` with the slot, so there the endpoint and
the token go on storage both slots share, and the unit needs a drop-in. See Firmware updates in
the [top-level README](../README.md#firmware-updates).

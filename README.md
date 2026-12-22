# pigeond

A PidgeIoT pigeon for embedded Linux. One small daemon per sign: it polls the pigeon's shadow
over HTTPS, writes a new target config into the sign's Redis, hands a new firmware image to a
root installer, reports what runs back, and sends telemetry and its own warnings. It speaks the
same device contract as the Zephyr `pigeon` library; the PidgeIoT repository's `docs/api.md`
(Device API) is the authority.


## Licence

AGPL-3.0-only, the same licence as PidgeIoT and its `capsules` crate (the owner's ruling,
2026-11-07). The text is in `LICENSE`.

The wire shapes in `src/wire.rs` are copied rather than imported from `capsules` because its
lockfile needs Rust 1.89, which older Yocto toolchains do not carry; copying a dozen fields keeps
this lockfile at Rust 1.85. The paired definitions are `capsules::PigeonShadow`,
`PigeonShadowReportRequest`, `TelemetryBatch`, `FirmwareTarget` and the `MAX_*` caps; change both
sides together.

## What it does

Each round, at the applied config's `telemetry_interval` (else `default_interval_secs`, never
under 5 s):

1. `GET <endpoint>/shadow`. The route sends no ETag, so the version is the change test.
2. Apply when `target_version` differs from `current_version`, in either direction. A version
   already applied under this boot is only reported. After a reboot the Redis tables are written
   again even when in sync, because the sign reloads its XML into Redis at boot; the kernel boot
   id tells a reboot from a daemon restart. Until the first poll gets through, that rewrite comes
   from the copy of the applied config in the state file, so a sign that reboots during an
   outage gets its config back without waiting for the backend.
3. On a clean apply, `POST <endpoint>/shadow` with the config as applied and the version.
   While the target names firmware the device does not run yet, the version stays below the
   target (see [Firmware updates](#firmware-updates)).
4. With `update_dir` set, act on `target_config.firmware`: download, check and hand it to the
   installer.
5. Take a telemetry reading and send everything pending as one batch with `age_secs`.
6. Upload new warnings and errors as one log chunk, if there are any. A line that repeats the one
   logged just before it is not uploaded again, so a fault that warns every round (Redis down)
   costs one chunk, not one a round.

A config that fails to validate or to write is never reported as applied, and the old one keeps
running; each `target_version` gets three tries, and a new version reopens them. Only a config
that fails to validate spends a try: a Redis that is down, wants a password (`redis_noauth`), is
still loading (`redis_loading`) or misses the notify is the sign's state, so the write is retried
every round until it lands.

### The sign's config

Five top-level keys of `target_config`, one per table, each a JSON object or array:
`ipd_layout`, `ipd_data_items`, `ipd_conditions`, `ipd_thresholds`, `ipd_schedules`. Top-level
keys so a flock can share one table while a sign overrides another. A table absent from the
config is left alone, and only tables whose content changed are rewritten.

`apply = "redis"` writes each table as one Redis string key of the same name holding its JSON
text, all in one `MULTI`/`EXEC`, then optionally `PUBLISH`es the table names. The sign
software's real key layout, its reload signal and the XML files are the vendor's to name; one
key per table is the shape those grow from. `apply = "noop"` accepts every config and writes
nothing, for a bench with no sign software. The reported `current_config` carries only what the
daemon applies, `telemetry_interval` and the five tables, plus `firmware` for the bundle the
running slot came from when that is known. `reboot`, `log` and any other key are not acted on,
so they are left out rather than reported as done.

### Telemetry

| Key | |
|---|---|
| `uptime_s` | `/proc/uptime` |
| `boot_id` | first 8 characters of the kernel boot id |
| `agent_version` | this build |
| `applied_version` | last cleanly applied `target_version`, or `none` |
| `apply_state`, `apply_error` | `none`, `ok` or `error` with a short code |
| `redis` | `ok` or `down`, from a `PING` |
| `fw_version` | the running bundle's version, or `unknown` |
| `fw_slot` | `rauc.slot` from the kernel command line |
| `update_state` | `idle`, `downloading`, `installing`, `awaiting_reboot`, `confirmed`, `rolled_back`, `failed` |
| `update_error` | why, as a short code (`size`, `sha256`, `download`, `install:...`, ...) |
| anything else | the sign-health hook: `key=value` lines from `health_file` |

The `fw_*` and `update_*` keys are sent only with `update_dir` set. The hook is the `Health`
trait; it cannot overwrite the daemon's keys, and adds at most 64 keys and 8 KiB to a reading,
logging a warning when it is cut. Readings taken while the backend is unreachable are kept (up
to 64, a day old at most) and arrive later with their ages. Each reading is one billable
message, batched or not.

### Failures

- `401`: hold 60 s, doubling to 15 min, and re-read the token file. A refreshed token installs by
  replacing `/etc/pigeond/token`: `pigeond-token.path` restarts the daemon when the file changes,
  because the `LoadCredential=` copy it reads is made only at service start.
- `429`: hold for `Retry-After`.
- A network error or `5xx`: 5 s, doubling up to the poll interval. The warning names the kind
  (`dns`, `connect`, `timeout`, `tls`, `5xx`, ...), so a clock before NTP or a root missing from
  the bundle reads differently from a failing backend.
- A failed firmware download: hold 60 s, doubling to 15 min. Each try fetches the whole image.

Every hold adds up to half again at random, an auth hold up to a whole floor again, and the first
round after start waits a random part of one interval. The failed-auth limit is 10 a minute per
source address, and signs behind one NAT that were provisioned together also expire together:
without the jitter they would retry in step and lock the site out. With a firmware install
pending the first round runs at once, since a new slot is on its gate's clock. No failure clears
config, state or token.

Tokens expire a year after they are minted, and there is no device route to rotate one yet, so
a token file has to be replaced before then.

### Firmware updates

For an A/B Linux image whose updates a root installer applies (RAUC in the demo image).
pigeond stays unprivileged: it never installs or reboots, it only exchanges files with two root
units in `update_dir`, which must survive a slot change (`/data/pigeond` in the demo). The
state file moves there too unless `state_file` names another place. The shipped unit's
`ProtectSystem=strict` keeps both out of reach, so a drop-in adds `ReadWritePaths=` naming
`update_dir`, and `RuntimeDirectory=pigeond` for `/run/pigeond/checked-in`; without them every
update rolls back.

1. A `target_config.firmware` of `{version, size, sha256}` that the running slot does not run is
   fetched whole with one `GET <endpoint>/firmware` (no `Range`, so the per-request limit never
   applies) into `bundle.raucb.part`, streamed to disk with a size cap from the target and a
   timeout that allows 16 KiB/s. A link that sends nothing for 60 s ends the try. A wrong size
   or sha256 gives the target up.
2. The checked image is renamed `bundle.raucb`. pigeond removes any old `install-result`,
   writes its own record, `pending` (`sha256`, `version`, `size`, `target_version`,
   `from_slot`, `boot_id`), then `install-request` (`{"version","size","sha256"}`).
3. The installer unit runs the install, writes `install-result` (`{"ok":true}` or
   `{"ok":false,"error":"..."}`), removes the request and reboots on success.
4. After the boot, `rauc.slot` on `/proc/cmdline` tells which slot runs. The other slot than
   `from_slot`: once a poll and a report both get through, pigeond creates
   `/run/pigeond/checked-in`, which a root gate unit waits on before marking the slot good, and
   records the bundle as the slot's. Without it the gate reboots and the bootloader goes back.
   The same slot after an install that went through is a rollback. So is a slot that checked
   in and was left anyway (the check-in came after the gate's deadline): the slot booted then
   reports its firmware as unknown.

pigeond saves the outcome to its state file before it removes `pending`, so a power cut in
between settles the install again rather than losing it. A restart between writing `pending`
and the request starts the target over.

`current_version` reaches `target_version` only once the target's firmware runs, or when the
target names none; until then it stays at the backend's copy below the target, or 0 when that
copy already claims it, so the dashboard reads "Behind". Table applies go ahead meanwhile.

A target that fails (wrong size or hash, an install that fails, a rollback) is not tried again
for the same sha256 and `target_version`; a new target, such as the dashboard's re-push, reopens
it. A download that fails on the network, the backend or the disk is held 60 s, then 120 s, and
given up after three tries, so an outage of seconds cannot spend them all. A full disk gives the
target up at once, as `no_space`. The download runs inside the round, so a large image delays
that round's telemetry.

Without `update_dir` a firmware target is logged once as not acted on and never reported as
applied.

## Running it

```sh
pigeond --config /etc/pigeond/pigeond.toml
cargo run -- --config dev.toml --dev --once  # http:// endpoint, one round, exit 0 if it got through
```

`--dev` exists only in debug builds; a release binary refuses it, so no shipped binary can send
its token over plain http.

The configuration template with every key is
`meta-pidgeond/recipes-connectivity/pigeond/files/pigeond.toml`, and the systemd units sit
beside it. The token is its own file, one line, root-owned and readable by the `pigeond` group;
it is never logged.

## Building

```sh
cargo test
scripts/build-static.sh     # dist/pigeond-<version>-<target>.tar.gz and .sha256
```

The script builds static musl binaries for `x86_64-unknown-linux-musl` and
`armv7-unknown-linux-musleabihf`, adding the rustup targets if needed. It needs clang, for ring's
C code; the armv7 build links with the toolchain's own `rust-lld`. About 1.8 MB and 1.2 MB.

`meta-pidgeond/` is the Yocto layer that installs the tarball; see its README.

## Dependencies

- `serde`, `serde_json`: the wire shapes and the state file.
- `ureq` with `rustls` (ring, bundled webpki roots): blocking HTTPS with no async runtime, no
  OpenSSL and no dependence on the image's CA store. The roots are frozen into the binary until a
  new one ships. Held at 3.5 in `Cargo.toml` by choice: 3.6 swaps ring for aws-lc-rs behind the
  same feature, another C build that `scripts/build-static.sh` has not been tried with for armv7.
  No later ureq minor is taken until it has.
- `ring`: the sha256 of a downloaded firmware image. rustls already builds it at this version,
  so naming it adds no crate.

Everything else is `std`: the config file is a flat TOML subset parsed by hand, and Redis is
spoken over a hand-written RESP2 client, because the `redis` crate needs Rust 1.88 and enables
much more by default than the six commands used here.

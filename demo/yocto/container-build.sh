#!/usr/bin/env bash
# Runs inside the build container: check out the pinned layers, write the build config and run
# BitBake. Bash because oe-init-build-env is sourced.
set -eu

cache=${DEMO_CACHE:?}
src=${DEMO_SRC:?}
top=$cache/yocto
layers=$top/layers
build=$top/build

exec >>"${DEMO_LOG:?}" 2>&1
trap 'echo $? >"${DEMO_MARKER:?}"' EXIT

echo "Build started $(date -u +%Y-%m-%dT%H:%M:%SZ): $*"

mkdir -p "$layers" "$build/conf"
while read -r name url commit; do
  case $name in
  '' | '#'*) continue ;;
  esac
  dir=$layers/$name
  if [ ! -d "$dir/.git" ]; then
    git clone --quiet "$url" "$dir"
  fi
  if ! git -C "$dir" cat-file -e "$commit^{commit}" 2>/dev/null; then
    git -C "$dir" fetch --quiet origin
  fi
  git -C "$dir" -c advice.detachedHead=false checkout --quiet --detach "$commit"
  echo "$name $(git -C "$dir" rev-parse HEAD)"
done <"$src/layers.txt"

cat >"$build/conf/bblayers.conf" <<CONF
BBPATH = "\${TOPDIR}"
BBFILES ?= ""
BBLAYERS = " \\
  $layers/openembedded-core/meta \\
  $layers/meta-rauc \\
  $layers/meta-rauc-community/meta-rauc-qemux86 \\
  $src/meta-update-demo \\
"
CONF

cat >"$build/conf/site.conf" <<CONF
DL_DIR = "$top/downloads"
SSTATE_DIR = "$top/sstate"
BB_HASHSERVE_DB_DIR = "\${SSTATE_DIR}"
DEMO_CA_DIR = "$cache/demo-ca"
DEMO_SSH_DIR = "$cache/ssh"
RAUC_KEY_FILE = "$cache/demo-ca/signer.key.pem"
RAUC_CERT_FILE = "$cache/demo-ca/signer.cert.pem"
RAUC_KEYRING_FILE = "ca.cert.pem"
CONF

cp "$src/conf/local.conf" "$build/conf/local.conf"

# oe-init-build-env finds bitbake beside openembedded-core and reads variables that may be unset
cd "$layers/openembedded-core"
set +u
# shellcheck source=/dev/null
. ./oe-init-build-env "$build" >/dev/null
set -u

if [ $# -eq 0 ]; then
  set -- core-image-minimal qemu-demo-bundle
fi
time bitbake "$@"
echo "Build ended $(date -u +%Y-%m-%dT%H:%M:%SZ)"

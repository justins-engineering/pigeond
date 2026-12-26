#!/bin/sh
# Build the image and the bundle in a plain container, detached. Arguments are BitBake targets
# (default: core-image-minimal qemu-demo-bundle). DEMO_VERSION (default 1.0) names the image and
# bundle; output is kept under yocto/out/<version>/. Prints the container id, the log and the
# exit marker to watch.
set -eu

src=$(cd "$(dirname "$0")" && pwd)
repo=$(cd "$src/../.." && pwd)
cache=${DEMO_CACHE:-$HOME/.cache/linux-update-demo}
top=$cache/yocto
image=update-demo-yocto-img

if [ ! -e "$cache/demo-ca/signer.key.pem" ] || [ ! -e "$cache/ssh/demo_ed25519.pub" ]; then
  echo "Run make-keys.sh first" >&2
  exit 1
fi

docker build --quiet -t "$image" "$src" >/dev/null

mkdir -p "$top/logs" "$top/home"
stamp=$(date -u +%Y%m%dT%H%M%SZ)
log=$top/logs/build-$stamp.log
marker=$top/logs/build-$stamp.exit

# A plain container: no added capability, no device. The cache and the repository (read-only, so
# its layers can be added) sit at the same paths as on the host.
id=$(docker run -d --rm \
  --name update-demo-yocto \
  --user "$(id -u):$(id -g)" \
  -e HOME="$top/home" \
  -e DEMO_CACHE="$cache" \
  -e DEMO_SRC="$src" \
  -e DEMO_LOG="$log" \
  -e DEMO_MARKER="$marker" \
  -e DEMO_VERSION="${DEMO_VERSION:-1.0}" \
  -v "$cache:$cache" \
  -v "$repo:$repo:ro" \
  "$image" \
  bash "$src/container-build.sh" "$@")

echo "$id" >"$top/logs/build-$stamp.id"
echo "container $id"
echo "log $log"
echo "marker $marker"

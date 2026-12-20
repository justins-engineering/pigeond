#!/bin/sh
# Builds the pigeond the demo image carries: a static x86_64 musl debug build of one commit,
# packed as the tarball the meta-pidgeond recipe takes. Debug because the demo talks plain http
# to the local dev stack, and a release build refuses --dev. Built from a git archive, so the
# image holds exactly that commit whatever the working tree holds. Usage: build-pigeond.sh COMMIT
set -eu

src=$(cd "$(dirname "$0")" && pwd)
repo=$(cd "$src/../.." && pwd)
cache=${DEMO_CACHE:-$HOME/.cache/linux-update-demo}
out=$cache/p4-pigeond
target=x86_64-unknown-linux-musl
commit=${1:?usage: build-pigeond.sh COMMIT}

rev=$(git -C "$repo" rev-parse --short "$commit^{commit}")
tree=$out/src-$rev
rm -rf "$tree"
mkdir -p "$tree" "$out/dist"
git -C "$repo" archive "$rev" | tar -x -C "$tree"
version=$(sed -n 's/^version = "\(.*\)"/\1/p' "$tree/Cargo.toml" | head -n 1)

# Panic locations carry source paths; the remap keeps the build host's home out of the binary.
cargo_home=${CARGO_HOME:-$HOME/.cargo}
sysroot=$(cd "$repo" && rustc --print sysroot)
remap="--remap-path-prefix=$cargo_home=/cargo --remap-path-prefix=$tree=/pigeond"
remap="$remap --remap-path-prefix=$sysroot=/rustc"
(
  cd "$tree"
  CC_x86_64_unknown_linux_musl=clang CARGO_TARGET_DIR="$out/target" RUSTFLAGS="$remap" \
    cargo build --locked --target "$target"
)

name=pigeond-$version-$target
stage=$out/dist/$name
rm -rf "$stage"
mkdir -p "$stage"
# Debug info only: the binary stays a debug build (--dev allowed) at a tenth of the size.
strip --strip-debug -o "$stage/pigeond" "$out/target/$target/debug/pigeond"
echo "$rev" >"$stage/COMMIT"
tar -C "$out/dist" --owner=0 --group=0 --numeric-owner --mtime=@0 -czf "$stage.tar.gz" "$name"
rm -rf "$stage"
(cd "$out/dist" && sha256sum "$name.tar.gz" >"$name.tar.gz.sha256")
echo "$out/dist/$name.tar.gz from $rev, $(wc -c <"$stage.tar.gz") bytes"

#!/bin/sh
# Builds pigeond as one static musl binary per target and packs each as the tarball the
# meta-pidgeond recipe fetches, with its sha256 beside it.
#
# Needs rustup and clang. ring compiles C, and clang cross-compiles it for every target with no
# per-target GCC; the armv7 binary links with the toolchain's own rust-lld, so nothing beyond
# the rustup targets is installed. Usage: scripts/build-static.sh [target ...]
set -eu

cd "$(dirname "$0")/.."
targets=${*:-"x86_64-unknown-linux-musl armv7-unknown-linux-musleabihf"}
version=$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -n 1)
dist=dist

command -v clang >/dev/null || { echo "clang is required to compile ring's C code" >&2; exit 1; }
mkdir -p "$dist"

# Panic locations carry source paths. Without the remap the binary names the build host's home
# directory, and a build on another machine differs from this one.
cargo_home=${CARGO_HOME:-$HOME/.cargo}
sysroot=$(rustc --print sysroot)
remap="--remap-path-prefix=$cargo_home=/cargo --remap-path-prefix=$sysroot=/rust"
remap="$remap --remap-path-prefix=$PWD=/pigeond"

for target in $targets; do
  if ! rustup target list --installed | grep -qx "$target"; then
    rustup target add "$target"
  fi
  env_target=$(echo "$target" | tr '[:lower:]-' '[:upper:]_')
  cc_var="CC_$(echo "$target" | tr '-' '_')"
  case "$target" in
    x86_64-*) linker_env="" ;;
    *) linker_env="CARGO_TARGET_${env_target}_LINKER=rust-lld" ;;
  esac
  # shellcheck disable=SC2086 # linker_env is empty or one assignment
  env "$cc_var=clang" RUSTFLAGS="${RUSTFLAGS:-} $remap" $linker_env \
    cargo build --release --locked --target "$target"

  name="pigeond-$version-$target"
  stage="$dist/$name"
  rm -rf "$stage"
  mkdir -p "$stage"
  cp "target/$target/release/pigeond" "$stage/pigeond"
  tar -C "$dist" --owner=0 --group=0 --numeric-owner --mtime=@0 -czf "$dist/$name.tar.gz" "$name"
  rm -rf "$stage"
  (cd "$dist" && sha256sum "$name.tar.gz" > "$name.tar.gz.sha256")
  size=$(wc -c < "target/$target/release/pigeond")
  echo "$dist/$name.tar.gz  binary $size bytes  sha256 $(cut -d' ' -f1 "$dist/$name.tar.gz.sha256")"
done

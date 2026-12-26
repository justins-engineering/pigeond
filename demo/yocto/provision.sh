#!/bin/sh
# Puts a device's identity in the running guest's /data/identity: its endpoint, which carries
# the pigeon id, and its token. Both travel on stdin over the demo SSH forward and neither is
# printed. With no arguments it takes device.env and device-token in the cache's devstack folder.
# Usage: provision.sh [ENV_FILE TOKEN_FILE]
set -eu

src=$(cd "$(dirname "$0")" && pwd)
cache=${DEMO_CACHE:-$HOME/.cache/linux-update-demo}
env_file=${1:-$cache/devstack/device.env}
token_file=${2:-$cache/devstack/device-token}

endpoint=$(sed -n 's/^GUEST_ENDPOINT=//p' "$env_file")
if [ -z "$endpoint" ]; then
  echo "no GUEST_ENDPOINT in $env_file" >&2
  exit 1
fi
if [ ! -s "$token_file" ]; then
  echo "no token in $token_file" >&2
  exit 1
fi

# Only root can change /data/identity (the boot unit makes it), so every name written here is
# root's own, whatever pigeond has left in its folder. The endpoint first: the token's arrival
# starts pigeond through its path unit.
printf 'endpoint = "%s"\n' "$endpoint" |
  "$src/ssh.sh" 'umask 022 && cat >/data/identity/endpoint.toml.tmp &&
    mv /data/identity/endpoint.toml.tmp /data/identity/endpoint.toml'
"$src/ssh.sh" 'umask 027 && cat >/data/identity/token.tmp &&
  chown root:pigeond /data/identity/token.tmp && mv /data/identity/token.tmp /data/identity/token' \
  <"$token_file"
echo "provisioned the guest from $env_file and $token_file"

#!/bin/sh
# Puts a device's identity on the running guest's /data: its endpoint, which carries the pigeon
# id, and its token. Both travel on stdin over the demo SSH forward and neither is printed. With
# no arguments it takes the dev stack's seeded pigeon.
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

# The endpoint first: the token's arrival starts pigeond through its path unit.
printf 'endpoint = "%s"\n' "$endpoint" |
  "$src/ssh.sh" 'umask 022 && cat >/data/pigeond/endpoint.toml.tmp &&
    mv /data/pigeond/endpoint.toml.tmp /data/pigeond/endpoint.toml'
"$src/ssh.sh" 'umask 027 && cat >/data/pigeond/token.tmp &&
  chown root:pigeond /data/pigeond/token.tmp && mv /data/pigeond/token.tmp /data/pigeond/token' \
  <"$token_file"
echo "provisioned the guest from $env_file and $token_file"

#!/bin/sh
# Run a command on the demo guest as root, or open a shell. Each slot makes its own host key on
# first boot, so host keys are not remembered.
set -eu

cache=${DEMO_CACHE:-$HOME/.cache/linux-update-demo}

exec ssh \
  -i "$cache/ssh/demo_ed25519" \
  -p "${DEMO_SSH_PORT:-2222}" \
  -o StrictHostKeyChecking=no \
  -o UserKnownHostsFile=/dev/null \
  -o LogLevel=ERROR \
  root@127.0.0.1 "$@"

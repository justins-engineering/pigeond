# Shows which demo image and slot a login shell runs on.
printf 'Update demo image %s, slot %s\n' "$(cat /etc/update-demo-version)" \
  "$(sed -n 's/.*rauc\.slot=\([^ ]*\).*/\1/p' /proc/cmdline)"

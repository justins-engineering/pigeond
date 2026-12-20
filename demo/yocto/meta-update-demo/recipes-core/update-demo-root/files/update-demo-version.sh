# Shows which demo image and slot a login shell runs on.
echo "Update demo image $(cat /etc/update-demo-version), slot $(sed -n 's/.*rauc\.slot=\([^ ]*\).*/\1/p' /proc/cmdline)"

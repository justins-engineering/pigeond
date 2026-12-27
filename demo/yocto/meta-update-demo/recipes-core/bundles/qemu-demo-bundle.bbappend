# The bundle carries the root file system only. The EFI partition holds GRUB and its config,
# which no demo version changes, so an update never rewrites the bootloader.
RAUC_BUNDLE_SLOTS = "rootfs"
RAUC_BUNDLE_VERSION = "${DEMO_VERSION}"

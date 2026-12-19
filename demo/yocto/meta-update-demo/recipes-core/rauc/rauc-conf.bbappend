# The keyring is the demo CA's certificate (RAUC_KEYRING_FILE in site.conf), never the
# development keys the community layer publishes
FILESEXTRAPATHS:prepend := "${DEMO_CA_DIR}:"

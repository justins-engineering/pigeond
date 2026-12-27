SUMMARY = "Demo SSH public key for root"
LICENSE = "MIT"
LIC_FILES_CHKSUM = "file://${COMMON_LICENSE_DIR}/MIT;md5=0835ade698e0bcf8506ecda2f7b4f302"

# Only the public half is named, so the private key can never be picked up
FILESEXTRAPATHS:prepend := "${DEMO_SSH_DIR}:"
SRC_URI = "file://demo_ed25519.pub"

S = "${UNPACKDIR}"

do_install() {
  install -d -m 0700 ${D}${ROOT_HOME}/.ssh
  install -m 0600 ${S}/demo_ed25519.pub ${D}${ROOT_HOME}/.ssh/authorized_keys
}

FILES:${PN} = "${ROOT_HOME}/.ssh"

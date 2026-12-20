# Update demo only, on top of the stock recipe and unit: the debug build from build-pigeond.sh,
# which may talk plain http to the local dev stack, its endpoint and token read from /data so
# one image serves every device, and in the version that is broken on purpose, a pigeond that
# never starts.
FILESEXTRAPATHS:prepend := "${THISDIR}/files:"

PIGEOND_RELEASE_URI = "file://${DEMO_PIGEOND_DIST}"
DEMO_BROKEN_VERSION = "1.2"

# The stock recipe's weak UNPACKDIR = WORKDIR, meant for releases before Styhead, is the last
# weak default parsed and so beats bitbake.conf's; Wrynose refuses it. Its LICENSE moves along.
UNPACKDIR = "${WORKDIR}/sources"
LIC_FILES_CHKSUM = "file://${UNPACKDIR}/LICENSE;md5=eb1e647870add0502f8f010b19de32af"

SRC_URI += "file://update-demo.conf \
            file://update-demo-broken.conf \
            file://update-demo-token.conf \
            file://update-demo.toml \
            "

do_install:append() {
  install -d ${D}${systemd_system_unitdir}/pigeond.service.d
  install -m 0644 ${UNPACKDIR}/update-demo.conf ${D}${systemd_system_unitdir}/pigeond.service.d/
  if [ "${DEMO_VERSION}" = "${DEMO_BROKEN_VERSION}" ]; then
    install -m 0644 ${UNPACKDIR}/update-demo-broken.conf \
      ${D}${systemd_system_unitdir}/pigeond.service.d/
  fi
  install -d ${D}${systemd_system_unitdir}/pigeond-token.path.d
  install -m 0644 ${UNPACKDIR}/update-demo-token.conf \
    ${D}${systemd_system_unitdir}/pigeond-token.path.d/
  # Replaces the stock template, which names the production endpoint.
  install -m 0644 ${UNPACKDIR}/update-demo.toml ${D}${sysconfdir}/pigeond/pigeond.toml
}

# The systemd class packages only the units SYSTEMD_SERVICE names; the stock recipe leaves out the
# one its path unit runs.
FILES:${PN} += "${systemd_system_unitdir}/pigeond-token.service \
                ${systemd_system_unitdir}/pigeond.service.d \
                ${systemd_system_unitdir}/pigeond-token.path.d"

SUMMARY = "Update demo: root's side of a firmware update"
DESCRIPTION = "Units and scripts that install what pigeond downloaded, keep a slot only once \
pigeond checks in from it, and name the demo image's version on the console."
LICENSE = "AGPL-3.0-only"
LIC_FILES_CHKSUM = "file://${COMMON_LICENSE_DIR}/AGPL-3.0-only;md5=73f1eb20517c55bf9493b7dd6e480788"

SRC_URI = "file://update-demo-boot \
           file://update-demo-install \
           file://update-demo-gate \
           file://update-demo-boot.service \
           file://update-demo-install.path \
           file://update-demo-install.service \
           file://update-demo-gate.service \
           file://update-demo-version.sh \
           file://update-demo-rauc.conf \
           "

S = "${UNPACKDIR}"

inherit systemd allarch

SYSTEMD_SERVICE:${PN} = "update-demo-boot.service update-demo-install.path update-demo-gate.service"

# The installer runs rauc and the boot script chowns pigeond's folder.
RDEPENDS:${PN} = "rauc pigeond"

do_install() {
  install -d ${D}${libexecdir}/update-demo
  for f in update-demo-boot update-demo-install update-demo-gate; do
    install -m 0755 ${S}/$f ${D}${libexecdir}/update-demo/$f
  done
  install -d ${D}${systemd_system_unitdir}
  for f in update-demo-boot.service update-demo-install.path update-demo-install.service \
      update-demo-gate.service; do
    install -m 0644 ${S}/$f ${D}${systemd_system_unitdir}/$f
  done
  # The bus reads this folder after RAUC's policy in ${datadir}, and the later rule wins.
  install -d ${D}${sysconfdir}/dbus-1/system.d
  install -m 0644 ${S}/update-demo-rauc.conf ${D}${sysconfdir}/dbus-1/system.d/

  # One build variable names every image; a person reads it at the console prompt or a login.
  install -d ${D}${sysconfdir}/issue.d ${D}${sysconfdir}/profile.d
  echo "${DEMO_VERSION}" >${D}${sysconfdir}/update-demo-version
  printf 'Update demo image %s\n\n' "${DEMO_VERSION}" >${D}${sysconfdir}/issue.d/update-demo.issue
  install -m 0644 ${S}/update-demo-version.sh ${D}${sysconfdir}/profile.d/update-demo-version.sh
}

# The systemd class packages only the units SYSTEMD_SERVICE names, not the one the path unit runs.
FILES:${PN} += "${libexecdir}/update-demo ${sysconfdir}/issue.d \
                ${systemd_system_unitdir}/update-demo-install.service"

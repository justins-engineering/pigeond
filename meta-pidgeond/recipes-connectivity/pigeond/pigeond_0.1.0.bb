SUMMARY = "PidgeIoT device client"
DESCRIPTION = "pigeond follows a PidgeIoT pigeon's shadow over HTTPS, writes the sign's \
configuration into Redis, and reports telemetry and logs. Installed as a prebuilt static binary, \
so the build needs no Rust toolchain and works with any libc."
HOMEPAGE = "https://pidgeiot.com"
LICENSE = "AGPL-3.0-only"
LIC_FILES_CHKSUM = "file://${WORKDIR}/LICENSE;md5=eb1e647870add0502f8f010b19de32af"

# Release tarballs from scripts/build-static.sh. By default the recipe takes them from
# files/dist/ beside it; to fetch from a release host instead, set PIGEOND_RELEASE_URI and the
# matching PIGEOND_SHA256 (the .sha256 file the script writes) in local.conf or a bbappend.
PIGEOND_RELEASE_URI ?= "file://dist"
PIGEOND_SHA256 ?= ""

PIGEOND_TRIPLE = "unsupported"
PIGEOND_TRIPLE:x86-64 = "x86_64-unknown-linux-musl"
PIGEOND_TRIPLE:armv7a = "armv7-unknown-linux-musleabihf"
# Cortex-A7 and A15 tunes set armv7ve instead of armv7a. They run ARMv7-A code and always carry
# VFPv4, and a static binary does not care about the image's float ABI.
PIGEOND_TRIPLE:armv7ve = "armv7-unknown-linux-musleabihf"

python () {
    if d.getVar('PIGEOND_TRIPLE') == 'unsupported':
        raise bb.parse.SkipRecipe("pigeond ships prebuilt for x86-64 and ARMv7-A/VE only")
}

SRC_URI = "${PIGEOND_RELEASE_URI}/pigeond-${PV}-${PIGEOND_TRIPLE}.tar.gz;name=bin \
           file://LICENSE \
           file://pigeond.service \
           file://pigeond-token.path \
           file://pigeond-token.service \
           file://pigeond.toml \
           "
SRC_URI[bin.sha256sum] = "${PIGEOND_SHA256}"

# UNPACKDIR arrived in Styhead; older releases unpack into WORKDIR.
UNPACKDIR ??= "${WORKDIR}"
S = "${UNPACKDIR}/pigeond-${PV}-${PIGEOND_TRIPLE}"

inherit systemd useradd

USERADD_PACKAGES = "${PN}"
USERADD_PARAM:${PN} = "--system --home-dir /var/lib/pigeond --no-create-home \
                       --shell /sbin/nologin --user-group pigeond"

SYSTEMD_SERVICE:${PN} = "pigeond.service pigeond-token.path"
# The systemd class packages only the units named above, not the one the path unit starts.
FILES:${PN} += "${systemd_system_unitdir}/pigeond-token.service"

do_configure[noexec] = "1"
do_compile[noexec] = "1"

do_install() {
    install -d ${D}${bindir}
    install -m 0755 ${S}/pigeond ${D}${bindir}/pigeond
    install -d ${D}${systemd_system_unitdir}
    for unit in pigeond.service pigeond-token.path pigeond-token.service; do
        install -m 0644 ${UNPACKDIR}/$unit ${D}${systemd_system_unitdir}/$unit
    done
    # The token is written here per sign at provisioning, never by the image.
    install -d -m 0750 -o root -g pigeond ${D}${sysconfdir}/pigeond
    install -m 0644 ${UNPACKDIR}/pigeond.toml ${D}${sysconfdir}/pigeond/pigeond.toml
}

CONFFILES:${PN} = "${sysconfdir}/pigeond/pigeond.toml"

# Static, already stripped, built outside this build.
INHIBIT_PACKAGE_STRIP = "1"
INHIBIT_PACKAGE_DEBUG_SPLIT = "1"
INSANE_SKIP:${PN} += "already-stripped ldflags"

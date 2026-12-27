# Build host for Yocto Wrynose. Ubuntu 24.04 is on the release's tested host list.
FROM ubuntu:24.04@sha256:b70dd3c4c01054b2d52f59986b17a9b070612a0a8eee1bc8a8dde885bd120e18

# The host packages the Yocto 6.0 manual lists for Ubuntu
RUN apt-get update \
  && DEBIAN_FRONTEND=noninteractive apt-get install -y --no-install-recommends \
    build-essential \
    ca-certificates \
    chrpath \
    cpio \
    debianutils \
    diffstat \
    file \
    gawk \
    gcc \
    git \
    iputils-ping \
    libacl1 \
    locales \
    lz4 \
    python3 \
    python3-git \
    python3-jinja2 \
    python3-pexpect \
    python3-pip \
    python3-subunit \
    socat \
    texinfo \
    unzip \
    wget \
    xz-utils \
    zstd \
  && rm -rf /var/lib/apt/lists/* \
  && locale-gen en_US.UTF-8

# BitBake refuses to run without a UTF-8 locale
ENV LANG=en_US.UTF-8

# Everything needed to build and test in one image: a toolchain, a throwaway
# Ceph cluster, and QEMU with a distribution kernel for the guest.
FROM debian:trixie-slim
RUN apt-get update && apt-get install -y --no-install-recommends \
      build-essential pkg-config clang libclang-dev ca-certificates curl git \
      libcephfs-dev libseccomp-dev libcap-ng-dev \
      ceph-mon ceph-osd ceph-mds ceph-mgr ceph-common \
      qemu-utils $([ "$(dpkg --print-architecture)" = arm64 ] && echo qemu-system-arm || echo qemu-system-x86) \
      busybox-static cpio kmod procps strace attr python3 fio util-linux uuid-runtime \
    && (apt-get install -y --no-install-recommends linux-image-$(dpkg --print-architecture) || true) \
    && rm -rf /var/lib/apt/lists/*
ENV RUSTUP_HOME=/opt/rustup CARGO_HOME=/opt/cargo PATH=/opt/cargo/bin:$PATH
RUN curl -sSf https://sh.rustup.rs | sh -s -- -y --profile minimal -c clippy -c rustfmt
WORKDIR /work
# Used by the tests to lay out directories as root.
RUN apt-get update && apt-get install -y --no-install-recommends python3-cephfs && rm -rf /var/lib/apt/lists/*
# Home directories for the guest, from an NFS server that does not trust root.
RUN apt-get update && apt-get install -y --no-install-recommends nfs-kernel-server nfs-common && rm -rf /var/lib/apt/lists/*

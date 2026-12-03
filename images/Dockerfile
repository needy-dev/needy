# syntax=docker/dockerfile:1
# Builds everything an actor or executor needs.
#   docker build -f images/Dockerfile --target actor --output type=local,dest=OUT .
#   docker build -f images/Dockerfile --target actor-base -t actor-base .
#   docker build -f images/Dockerfile --target executor-base -t executor-base .
#   docker build -f images/Dockerfile --target executor -t needy-executor .
#   docker build -f images/Dockerfile --target actor-container -t needy-actor .
#   docker build -f images/Dockerfile --platform linux/arm64 --target actor-macos-vz --output type=local,dest=OUT .
#   docker build -f images/Dockerfile --target guest --output type=local,dest=OUT .
# Stages build for the platform they run on: `uname -m` picks the musl
# target and the kernel configuration. The Firecracker actor (`actor`) is
# x86_64 only; the `macos-vz` actor (`actor-macos-vz`, Virtualization.framework
# on Apple silicon) is arm64 only.
#
# The published images are `actor-base` and `executor-base`
# (`ghcr.io/needy-dev/needy/actor-base` and `.../executor-base`); the VM
# files, `needy-actor` and `needy-executor` are derived from them. See
# docs/ai/references/architecture/2026-11-25-layered-oci-base-spec.md (B1,
# B3, B6).
#
# The actor images are base images: they hold no needy of their own, only
# the boot stub and the shim stub (`images/stub/`). The daemon injects its
# own guest needy (the `guest` target's) when an actor starts. BASE_ABI is
# the base ABI the images record (`needy_core_actor::image::base::ABI`, which
# a test keeps equal); see
# docs/ai/references/architecture/2026-11-12-actor-images-design.md.
ARG KERNEL_VERSION=6.18.62
ARG FIRECRACKER_VERSION=v1.17.0
ARG BASE_ABI=1
# The distribution root of the published images (`actor-base`,
# `executor-base`), pinned by the digest of its multi-architecture index, so
# their first layers are exactly the distribution's and their DiffIDs match
# upstream's. Resolved 2026-11-25 with
# `docker buildx imagetools inspect ubuntu:24.04` (tag `noble-20261110.1`;
# linux/amd64 sha256:9a04f13b3f80ef056361e30868593b1cfd2279fe19e4081cb93a90bf56819d6a,
# linux/arm64 sha256:cd04f18ea6639206fcecf4c148bde909cd08098e1d0569117c2af59242059558).
# Source: https://github.com/docker-library/official-images/blob/df4e0c3a4ebc7c2daee538d2f130776a93ac2111/library/ubuntu#L33-L45
# Reference: https://hub.docker.com/_/ubuntu
# NOTICE: the release workflow pulls `UBUNTU_IMAGE@UBUNTU_DIGEST` from the
# labels `actor-base` records and checks its DiffIDs are `actor-base`'s
# first; a new digest is a new root, which invalidates every step cache once
# (B6 of the spec above). The build-only stages below keep `ubuntu:24.04`.
ARG UBUNTU_IMAGE=docker.io/library/ubuntu:24.04
ARG UBUNTU_DIGEST=sha256:562111b88caa79c71391c0c4d3c2114a7d5c35915c20561fd893cb1e07929e6b

# Static needy binary for guests and executors.
# NOTICE: the cache mount on /src/target is shared by every build on this
# builder, whatever source tree it came from: a cache mount's `id` defaults to
# its target path, and "your build should work with any contents of the cache
# directory as another build may overwrite the files",
# https://github.com/moby/buildkit/blob/v0.16.0/frontend/dockerfile/docs/reference.md?plain=1#L745-L766
# Cargo takes a workspace crate as fresh when no source file is newer than
# the dep-info file of its last build,
# https://github.com/rust-lang/cargo/blob/rust-1.85.0/src/cargo/core/compiler/fingerprint/mod.rs#L227-L237
# and COPY keeps the context's mtimes, so a tree unpacked from `git archive`
# (files dated at their commit) looked older than artifacts another tree had
# left in the cache, and cargo shipped those. Touching the sources first makes
# every workspace crate newer than anything in the cache, so it is rebuilt
# from this tree; registry crates, fingerprinted by version and checksum, stay
# cached. A cache `id` per tree would not do: two commits of one tree share
# it, and the older-looking files of the second meet the first's artifacts.
FROM rust:1 AS needy
RUN apt-get update && apt-get install -y --no-install-recommends musl-tools && rm -rf /var/lib/apt/lists/* \
 && rustup target add "$(uname -m)-unknown-linux-musl"
WORKDIR /src
COPY . .
RUN --mount=type=cache,target=/usr/local/cargo/registry --mount=type=cache,target=/src/target \
    find /src -path /src/target -prune -o -type f -exec touch {} + \
 && target="$(uname -m)-unknown-linux-musl" \
 && cargo build --release --target "$target" -p needy-cli \
 && cp "target/$target/release/needy" /needy

# needy.exe for Windows executors.
FROM rust:1 AS needy-windows
RUN apt-get update && apt-get install -y --no-install-recommends gcc-mingw-w64-x86-64 && rm -rf /var/lib/apt/lists/* \
 && rustup target add x86_64-pc-windows-gnu
WORKDIR /src
COPY . .
# NOTICE: the sources are touched for the reason given in the `needy` stage.
RUN --mount=type=cache,target=/usr/local/cargo/registry --mount=type=cache,target=/src/target \
    find /src -path /src/target -prune -o -type f -exec touch {} + \
 && cargo build --release --target x86_64-pc-windows-gnu -p needy-cli \
 && cp target/x86_64-pc-windows-gnu/release/needy.exe /needy.exe

FROM scratch AS windows
COPY --from=needy-windows /needy.exe /needy.exe

# The guest needy the daemon injects into actors, for this platform: what
# `make guest` writes as bin/needy-linux-<arch>.
FROM scratch AS guest
COPY --from=needy /needy /needy

# The e2e harness (`cargo xtask e2e`) as a static binary next to the static
# needy, for Linux hosts that run cells but build nothing (`--hosts`, role
# `run`): a build host exports both with the images.
# NOTICE: built on the `needy` stage with the same cache mounts, and the
# sources touched again for the reason given there.
FROM needy AS xtask
RUN --mount=type=cache,target=/usr/local/cargo/registry --mount=type=cache,target=/src/target \
    find /src -path /src/target -prune -o -type f -exec touch {} + \
 && target="$(uname -m)-unknown-linux-musl" \
 && cargo build --release --locked --target "$target" -p xtask \
 && cp "target/$target/release/xtask" /xtask

FROM scratch AS e2e
COPY --from=needy /needy /needy
COPY --from=xtask /xtask /xtask

# The base image's `/.needy` (base ABI): the boot stub (`init`) and the shim
# stub (`proxy`), static musl C programs with no needy code, so an image
# works with every needy of its base ABI; an empty placeholder where the
# guest needy goes (`needy`); the directory a VM's boot stub mounts the
# guest disk at (`disk`); the directory a container driver binds the
# actor's channels on (`channels`); the script that shims an image's shells
# in place (`shim-image`, images/container/shim.sh), which `needy-actor`
# and images `FROM` `actor-base` run as their last step; and the base ABI it
# was built for (`base-abi`). The build fails unless the stubs are static.
FROM ubuntu:24.04 AS stubs
ARG BASE_ABI
RUN apt-get update && apt-get install -y --no-install-recommends gcc libc6-dev musl-tools binutils \
 && rm -rf /var/lib/apt/lists/*
COPY images/stub/ /src/
# The script stays in the image as `/.needy/shim-image`: an image `FROM`
# `needy-actor` or `actor-base` runs it as its last step, so the programs it
# adds are shims too (`examples/custom-image/Dockerfile`). Without arguments
# it shims Docker's default container PATH.
COPY --chmod=755 images/container/shim.sh /out/.needy/shim-image
RUN mkdir -p /out/.needy/disk /out/.needy/channels \
 && musl-gcc -static -Os -s -Wall -Werror -o /out/.needy/init /src/boot.c \
 && musl-gcc -static -Os -s -Wall -Werror -o /out/.needy/proxy /src/shim.c \
 && for stub in /out/.needy/init /out/.needy/proxy; do \
      if readelf -lW "$stub" | grep -q INTERP || readelf -dW "$stub" | grep -q '(NEEDED)'; then \
        echo "$stub is not statically linked" >&2; exit 1; \
      fi; \
    done \
 && : > /out/.needy/needy && chmod 755 /out/.needy/needy \
 && echo "$BASE_ABI" > /out/.needy/base-abi \
 && echo "$BASE_ABI" > /out/base-abi

# Guest kernel: Firecracker CI config, needy fragment, exec routing and fake sensors.
# Source: https://github.com/firecracker-microvm/firecracker/blob/95f868c8e345b1cc8faccd1a3c910b4989dc3f58/resources/guest_configs/microvm-kernel-ci-x86_64-6.18.config
# (v1.17.0; `images/kernel/firecracker-6.18.config` is an unchanged copy).
# On arm64 (the `macos-vz` actor) the base is Apple Containerization's arm64 config
# with `needy-arm64.config` on top (provenance in that file), and the result
# is the uncompressed `arch/arm64/boot/Image` Virtualization.framework boots.
# Reference: https://www.kernel.org/ (stable 6.18.y; the tarball URL below is
# pinned by KERNEL_VERSION).
FROM ubuntu:24.04 AS kernel
ARG KERNEL_VERSION
# The recipe's kernel identity (`crates/core/src/recipe/kernel.rs` says how
# each one becomes `uname` and `/proc/version`). Empty keeps the kernel's own.
ARG KERNELRELEASE=
ARG KBUILD_BUILD_VERSION=
ARG KBUILD_BUILD_USER=builder
ARG KBUILD_BUILD_HOST=needy
ARG KBUILD_BUILD_TIMESTAMP=
RUN apt-get update && DEBIAN_FRONTEND=noninteractive apt-get install -y --no-install-recommends \
      build-essential bc flex bison libelf-dev libssl-dev cpio python3 curl xz-utils ca-certificates \
 && rm -rf /var/lib/apt/lists/*
WORKDIR /linux
RUN curl -fsSL https://cdn.kernel.org/pub/linux/kernel/v6.x/linux-${KERNEL_VERSION}.tar.xz | tar xJ --strip-components=1
COPY images/kernel/firecracker-6.18.config images/kernel/containerization-arm64.config /tmp/
COPY images/kernel/needy.config images/kernel/needy-arm64.config /tmp/
COPY images/kernel/binfmt_needy.c fs/
COPY images/kernel/fake_coretemp.c drivers/hwmon/
RUN echo "obj-y += binfmt_needy.o" >> fs/Makefile \
 && echo "obj-y += fake_coretemp.o" >> drivers/hwmon/Makefile \
 && if [ "$(uname -m)" = aarch64 ]; then \
      cp /tmp/containerization-arm64.config .config \
      && scripts/kconfig/merge_config.sh -m .config /tmp/needy.config /tmp/needy-arm64.config >/dev/null; \
    else \
      cp /tmp/firecracker-6.18.config .config \
      && scripts/kconfig/merge_config.sh -m .config /tmp/needy.config >/dev/null; \
    fi \
 && scripts/config -d LOCALVERSION_AUTO --set-str LOCALVERSION "" \
 && make -s olddefconfig
# NOTICE: `KERNELRELEASE` works only on the make command line: the top
# Makefile assigns it, which hides the environment's value, and only a value
# whose origin is not that file replaces `scripts/setlocalversion`:
# https://github.com/gregkh/linux/blob/c3f63d70f236bb7685e6d11d1d9b5b351552e600/Makefile#L378-L381
# and #L1279-L1283 (v6.18.62). `KBUILD_BUILD_VERSION` from a recipe already
# holds the recipe's `SMP`/`PREEMPT_DYNAMIC` flags, so the configuration's
# flags (`smp-flag-y`, `preempt-flag-y`) are emptied on the command line, which
# overrides init/Makefile's assignments in the sub-make:
# https://github.com/gregkh/linux/blob/c3f63d70f236bb7685e6d11d1d9b5b351552e600/init/Makefile#L27-L38
# Both are internal names of this kernel version; recheck them when
# KERNEL_VERSION changes. Every module is built in (`obj-y`), so no module's
# vermagic has to match the new release.
RUN set --; \
    if [ -n "$KERNELRELEASE" ]; then set -- "$@" "KERNELRELEASE=$KERNELRELEASE"; fi; \
    if [ -n "$KBUILD_BUILD_VERSION" ]; then set -- "$@" smp-flag-y= preempt-flag-y=; fi; \
    KBUILD_BUILD_VERSION="$KBUILD_BUILD_VERSION" KBUILD_BUILD_USER="$KBUILD_BUILD_USER" \
    KBUILD_BUILD_HOST="$KBUILD_BUILD_HOST" KBUILD_BUILD_TIMESTAMP="$KBUILD_BUILD_TIMESTAMP" \
    make -s -j"$(nproc)" "$@" "$(if [ "$(uname -m)" = aarch64 ]; then echo Image; else echo vmlinux; fi)"

# Firecracker with needy's CPUID, SMBIOS and PCI identity patch, linked
# statically against musl as upstream releases are, so it runs on any Linux
# host whatever its glibc (Debian 12 has 2.36; a glibc build needed 2.38).
# Source: https://github.com/firecracker-microvm/firecracker/blob/95f868c8e345b1cc8faccd1a3c910b4989dc3f58/tools/release.sh#L64
# and #L162-L164 (v1.17.0: musl is the default libc and the only one releases use).
# Reference: https://github.com/firecracker-microvm/firecracker/blob/95f868c8e345b1cc8faccd1a3c910b4989dc3f58/docs/getting-started.md#building-firecracker
# NOTICE: the `seccompiler` crate links `libseccomp`
# (https://github.com/firecracker-microvm/firecracker/blob/95f868c8e345b1cc8faccd1a3c910b4989dc3f58/src/seccompiler/build.rs#L4-L7),
# so a static musl `libseccomp` goes into `/usr/local/lib`, and `musl-gcc`
# gets the kernel headers, as upstream's development container does:
# https://github.com/firecracker-microvm/firecracker/blob/95f868c8e345b1cc8faccd1a3c910b4989dc3f58/tools/devctr/Dockerfile#L41-L45
# and #L73-L90. The SHA-256 is the release's `libseccomp-2.6.1.tar.gz.SHA256SUM`:
# https://github.com/seccomp/libseccomp/releases/tag/v2.6.1
FROM rust:1 AS firecracker
ARG FIRECRACKER_VERSION
ARG LIBSECCOMP_VERSION=2.6.1
ARG LIBSECCOMP_SHA256=501f66c667225d53791b97e1d7cf85ab764c297d04881f60f38f451c4b0ee1be
RUN apt-get update && apt-get install -y --no-install-recommends libclang-dev cmake patch musl-tools gperf \
 && rm -rf /var/lib/apt/lists/* \
 && cd /usr/include/x86_64-linux-musl \
 && ln -s ../x86_64-linux-gnu/asm asm && ln -s ../linux linux && ln -s ../asm-generic asm-generic
RUN curl -fsSL -o /tmp/libseccomp.tar.gz \
      https://github.com/seccomp/libseccomp/releases/download/v${LIBSECCOMP_VERSION}/libseccomp-${LIBSECCOMP_VERSION}.tar.gz \
 && echo "${LIBSECCOMP_SHA256}  /tmp/libseccomp.tar.gz" | sha256sum -c - \
 && mkdir /tmp/libseccomp && tar xzf /tmp/libseccomp.tar.gz -C /tmp/libseccomp --strip-components=1 \
 && cd /tmp/libseccomp \
 && CC="musl-gcc -static" ./configure --prefix=/usr/local --enable-static=yes --enable-shared=false \
 && make -s -j"$(nproc)" && make -s install \
 && rm -rf /tmp/libseccomp /tmp/libseccomp.tar.gz
WORKDIR /fc
RUN curl -fsSL https://github.com/firecracker-microvm/firecracker/archive/refs/tags/${FIRECRACKER_VERSION}.tar.gz | tar xz --strip-components=1
COPY images/firecracker/needy.patch /tmp/
# The build fails unless the result is static: no program interpreter and no
# shared libraries.
RUN patch -p1 < /tmp/needy.patch \
 && cargo build --release -p firecracker --target x86_64-unknown-linux-musl \
 && cp build/cargo_target/x86_64-unknown-linux-musl/release/firecracker /firecracker \
 && if readelf -lW /firecracker | grep -q INTERP || readelf -dW /firecracker | grep -q '(NEEDED)'; then \
      echo "firecracker is not statically linked:" >&2; readelf -dW /firecracker | grep '(NEEDED)' >&2; exit 1; \
    fi

# `actor-base`, published as `ghcr.io/needy-dev/needy/actor-base`: the start
# of every actor image, for the VM and container drivers alike. Its layers,
# lowest first: the distribution's own (`UBUNTU_IMAGE` at `UBUNTU_DIGEST`,
# unchanged, so their DiffIDs are upstream's), the userland (common packages
# and the default `agent` user) and the needy layer (`/.needy`, see `stubs`),
# with the base ABI in its label. Nothing is flattened: an image `FROM` it
# starts with exactly its layers, which is how needy recognises the layers
# above the base (B4 of the layered OCI base spec). It has no container
# shims: `/usr/bin/bash` and the other shells are the real programs; the
# container drivers' `needy-actor` adds them (`actor-container`).
# Agent binaries (such as `opencode`) are installed via image layers or Dev
# Container features rather than baked into the base.
FROM ${UBUNTU_IMAGE}@${UBUNTU_DIGEST} AS actor-userland
# Pre-create empty mountpoint directories for first-class `host_fs` mounts in
# the single userland layer so `actor-base` keeps exactly two layers above the
# distribution root (verified by `.github/workflows/release.yml`).
RUN apt-get update && DEBIAN_FRONTEND=noninteractive apt-get install -y --no-install-recommends \
      bash git ripgrep ca-certificates curl sshfs fuse3 iproute2 procps less file xz-utils \
      pciutils dmidecode lm-sensors util-linux \
 && rm -rf /var/lib/apt/lists/* \
 && (userdel -r ubuntu 2>/dev/null || true) && useradd -m -u 1000 -s /bin/bash agent \
 && mkdir -p /Users /Volumes /Applications /opt/homebrew /private/tmp /private/var/folders /var/folders /mnt

FROM actor-userland AS actor-base
ARG BASE_ABI
ARG UBUNTU_IMAGE
ARG UBUNTU_DIGEST
COPY --from=stubs /out/.needy/ /.needy/
LABEL needy.base-abi=$BASE_ABI \
      org.opencontainers.image.base.name=$UBUNTU_IMAGE \
      org.opencontainers.image.base.digest=$UBUNTU_DIGEST

# The VM's userland: `actor-base` and what only a VM needs. `systemd` is not
# run (needy's init is PID 1); it brings `systemd-detect-virt`, which a cloud
# VM has and which reads the recipe's DMI identity.
FROM actor-base AS actor-root
RUN apt-get update && DEBIAN_FRONTEND=noninteractive apt-get install -y --no-install-recommends systemd \
 && rm -rf /var/lib/apt/lists/* /run/systemd/container \
 && mkdir -p /home/agent/workspace && chown agent:agent /home/agent/workspace

FROM ubuntu:24.04 AS actor-image
RUN apt-get update && apt-get install -y --no-install-recommends e2fsprogs && rm -rf /var/lib/apt/lists/*
COPY --from=actor-root / /r
# NOTICE: the image is sized to its content: the blocks `du` counts plus 10%
# and 64 MiB for ext4's journal, inode tables, bitmaps, directories and extent
# trees, and the inodes in use plus 10%. There is no room to grow on purpose:
# Firecracker attaches the rootfs read-only (`is_read_only` in
# `crates/core-actor/src/driver/linux_firecracker/config.rs`) and the guest's writable places are
# tmpfs. If the rootfs ever becomes writable, give it headroom here. A margin
# too small fails the build in `mke2fs -d` ("Could not allocate block");
# `e2fsck -fn` checks the result.
# TODO(rootfs): an EROFS image with compression would shrink the base rootfs
# further; deferred (out of scope for Track 3).
RUN set -eu; \
    kib=$(du -sk /r | cut -f1); inodes=$(find /r | wc -l); \
    mke2fs -q -t ext4 -N $((inodes + inodes / 10)) -d /r /rootfs.ext4 "$((kib + kib / 10 + 64 * 1024))k"; \
    e2fsck -fn /rootfs.ext4

FROM scratch AS actor
COPY --from=kernel /linux/vmlinux /vmlinux
COPY --from=actor-image /rootfs.ext4 /rootfs.ext4
COPY --from=firecracker /firecracker /firecracker
COPY --from=stubs /out/base-abi /base-abi

# The `macos-vz` actor's files, built with `--platform linux/arm64`: the
# uncompressed kernel Virtualization.framework boots and the actor rootfs.
# The VM process is vfkit, installed on the Mac, not built here.
# NOTICE: `initrd` is an empty initramfs (a cpio archive with only its
# trailer). vfkit always hands its Linux boot loader an initrd path, and an
# empty one fails (`invalid initial RAM disk path`, vfkit 0.6.4,
# https://github.com/crc-org/vfkit/blob/v0.6.4/pkg/vf/bootloader.go#L59-L63).
# Without `/init` in it the kernel mounts `root=` and starts `init=` as it
# does without an initrd: https://github.com/torvalds/linux/blob/v6.18/init/main.c#L1604-L1611
FROM ubuntu:24.04 AS macos-vz-initrd
RUN apt-get update && apt-get install -y --no-install-recommends cpio && rm -rf /var/lib/apt/lists/* \
 && cpio -o -H newc < /dev/null > /initrd

FROM scratch AS actor-macos-vz
COPY --from=kernel /linux/arch/arm64/boot/Image /Image
COPY --from=macos-vz-initrd /initrd /initrd
COPY --from=actor-image /rootfs.ext4 /rootfs.ext4
COPY --from=stubs /out/base-abi /base-abi

# The container actor image, `needy-actor`: `actor-base` and one layer,
# the shim step (images/container/shim.sh), which shims the shells in place;
# the guest needy reaches every other program through the trampolines it
# makes at each start. It adds nothing else: no systemd (a container's
# `systemd-detect-virt` would name the container anyway). sshfs, from
# `actor-base`, is there for Apple's `container`, whose actor mounts the
# workspace inside (a Mac has no FUSE for the host side); a Docker container
# actor's runtime mounts it on the host. It inherits `actor-base`'s
# `needy.base-abi` label, which the container drivers check, and `PATH`.
# It builds for x86_64 (Docker on Linux) and arm64 (Apple's `container` on
# Apple silicon, `--platform linux/arm64`).
# NOTICE: the base's layers are kept, not flattened, so `needy-actor`'s
# DiffIDs start with `actor-base`'s; the shells' real programs are stored
# twice (in the base at their paths, in the shim layer under
# `/.needy/real`), about 1.6 MB uncompressed (0.8 MB gzipped).
# TODO(base-images): `needy-actor` and `needy-executor` are compatibility
# images; drop them (this target and `executor`) once a release has shipped
# `actor-base` and `executor-base` and the docs and examples use them (B6 of
# docs/ai/references/architecture/2026-11-25-layered-oci-base-spec.md).
# Its labels name the `actor-base` it comes from: the release workflow
# passes the published name (BASE_NAME) and, when it pushed the base, its
# digest (BASE_DIGEST); built elsewhere they are empty, which replaces the
# distribution's names `actor-base` records. They come after the shim step
# so a changed digest does not rebuild it.
FROM actor-base AS actor-container
RUN /.needy/shim-image
ENTRYPOINT ["/.needy/init"]
ARG BASE_NAME=
ARG BASE_DIGEST=
LABEL org.opencontainers.image.base.name=$BASE_NAME \
      org.opencontainers.image.base.digest=$BASE_DIGEST

# `executor-base`, published as `ghcr.io/needy-dev/needy/executor-base`: a
# container where routed commands run, the `linux-container` executor
# driver's image. It is its own userland on the same pinned root, not
# `actor-base`'s: its packages are a build toolchain (python, node, a C
# compiler, ssh) and it carries this needy, which serves the executor.
FROM ${UBUNTU_IMAGE}@${UBUNTU_DIGEST} AS executor-base
ARG UBUNTU_IMAGE
ARG UBUNTU_DIGEST
RUN apt-get update && DEBIAN_FRONTEND=noninteractive apt-get install -y --no-install-recommends \
      bash git ripgrep ca-certificates curl openssh-sftp-server openssh-client python3 python3-pip \
      build-essential nodejs npm procps less file iproute2 \
 && rm -rf /var/lib/apt/lists/* \
 && userdel -r ubuntu 2>/dev/null; useradd -m -u 1000 -s /bin/bash agent \
 && mkdir -p /home/agent/workspace /run/needy && chown agent:agent /home/agent/workspace /run/needy
COPY --from=needy /needy /usr/local/bin/needy
LABEL org.opencontainers.image.base.name=$UBUNTU_IMAGE \
      org.opencontainers.image.base.digest=$UBUNTU_DIGEST
USER agent
WORKDIR /home/agent/workspace
CMD ["needy", "daemon", "executor", "--listen", "unix:/run/needy/executor.sock", "--name", "executor"]

# `needy-executor`, the compatibility name of `executor-base`: the same
# layers and configuration but its labels, which name the `executor-base`
# it comes from as `actor-container`'s do (see TODO(base-images) there).
FROM executor-base AS executor
ARG BASE_NAME=
ARG BASE_DIGEST=
LABEL org.opencontainers.image.base.name=$BASE_NAME \
      org.opencontainers.image.base.digest=$BASE_DIGEST

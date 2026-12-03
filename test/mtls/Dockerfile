# A small Linux guest for proving mutual TLS end to end, under QEMU.
#
#   ./test/mtls/run.sh
#
# Not the A/B device image in the top-level Dockerfile. That one exists to
# exercise a bootloader and is arm64 by construction; this one exists to
# exercise an HSM and builds for whatever the host is, so that QEMU can use
# KVM. The agent runs the sandbox tool: nothing here is about firmware.

# trixie for both stages, so the binary is linked against the libc it runs on.
FROM rust:1-trixie AS build
WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY src ./src
# The default features, which is what a device would get: `pkcs11` is among
# them, and that it is there without being asked for is part of what is tested.
RUN cargo build --release --locked

FROM debian:trixie-slim AS guest
RUN apt-get update \
    && DEBIAN_FRONTEND=noninteractive apt-get install -y --no-install-recommends \
        systemd systemd-sysv udev \
        "linux-image-$(dpkg --print-architecture)" \
        ca-certificates iproute2 openssl e2fsprogs \
        # A token in software, and the tools to put a key on any token.
        softhsm2 opensc \
        # A TPM as a token: the PKCS #11 module, and the tool that sets it up.
        libtpm2-pkcs11-1 libtpm2-pkcs11-tools tpm2-tools \
    && rm -rf /var/lib/apt/lists/*

COPY --from=build /src/target/release/nerves-hub-link-agent /usr/local/bin/
COPY --from=build /src/target/release/agent-ctl /usr/local/bin/

# Not root, as on a real device. `tss` is the group that may use the TPM.
RUN useradd --system --create-home --uid 10001 agent \
    && (getent group tss >/dev/null || groupadd --system tss) \
    && usermod -aG tss agent \
    && mkdir -p /data /seed \
    && passwd -d root

RUN mkdir -p /etc/systemd/network \
    && printf '[Match]\nName=en*\n\n[Network]\nDHCP=yes\n' \
        > /etc/systemd/network/10-ethernet.network \
    && systemctl enable systemd-networkd

COPY test/mtls/guest/provision.sh /usr/local/sbin/nhla-provision
COPY test/mtls/guest/provision.service /etc/systemd/system/nhla-provision.service
COPY test/mtls/guest/agent.service /etc/systemd/system/nerves-hub-link-agent.service
RUN chmod 0755 /usr/local/sbin/nhla-provision \
    && systemctl enable nhla-provision.service nerves-hub-link-agent.service \
    && ln -sf "$(cd /boot && ls vmlinuz-* | head -1)" /boot/vmlinuz \
    && ln -sf "$(cd /boot && ls initrd.img-* | head -1)" /boot/initrd.img

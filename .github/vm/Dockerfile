# The root file system of the test VM (see run.sh): what the privileged tests need, and Ubuntu's
# Linux 5.10, a published kernel with every module that Atellar uses.
FROM ubuntu:24.04
RUN apt-get update && DEBIAN_FRONTEND=noninteractive apt-get install -y --no-install-recommends \
    ca-certificates containerd iproute2 kmod nftables procps runc wireguard-tools
ADD --checksum=sha256:87f4063076e429c4bfa592d19545e881f84372446880de3947a2f6cc9229c51b \
    http://archive.ubuntu.com/ubuntu/pool/main/l/linux-signed-oem-5.10/linux-image-5.10.0-1057-oem_5.10.0-1057.61_amd64.deb /tmp/image.deb
ADD --checksum=sha256:680a1c717965e4b66d3f0528de246f06f551b789fd430370a5bfe92c3386ba17 \
    http://archive.ubuntu.com/ubuntu/pool/main/l/linux-oem-5.10/linux-modules-5.10.0-1057-oem_5.10.0-1057.61_amd64.deb /tmp/modules.deb
RUN dpkg-deb -x /tmp/image.deb / && dpkg-deb -x /tmp/modules.deb / && rm /tmp/*.deb && \
    mv /boot/vmlinuz-* /boot/vmlinuz && depmod 5.10.0-1057-oem
COPY init /init
# The image that the runtime tests start containers from.
COPY busybox.tar /

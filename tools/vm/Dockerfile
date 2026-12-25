# The root file system of the development VM (see README.md), with Ubuntu's current 6.8 kernel.
FROM ubuntu:24.04
RUN apt-get update && DEBIAN_FRONTEND=noninteractive apt-get install -y --no-install-recommends \
    docker.io containerd iproute2 nftables iptables wireguard-tools kmod curl socat ca-certificates \
    busybox-static postgresql-client
# Only unpacked: the packages' scripts would build an initramfs and look for a boot loader.
RUN cd /tmp && image=$(apt-cache depends linux-image-generic | awk '/Depends: linux-image-[0-9]/{print $2; exit}') && \
    apt-get download "$image" "$(echo "$image" | sed s/image/modules/)" "$(echo "$image" | sed s/image/modules-extra/)" && \
    for deb in *.deb; do dpkg-deb -x "$deb" /; done && rm ./*.deb && \
    mv /boot/vmlinuz-* /boot/vmlinuz && depmod "$(ls /lib/modules)"
COPY init /init

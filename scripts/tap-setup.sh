#!/bin/sh
# One-time host setup for SifrDB's tap networking (roadmap 4.3). Run with sudo after every WSL/host restart:
#
#   sudo scripts/tap-setup.sh            # creates sifr0 for $SUDO_USER
#   sudo scripts/tap-setup.sh --remove   # deletes it
#
# Creates a persistent multi-queue tap device `sifr0` owned by the invoking user, so QEMU (running as that user, no
# capabilities) can attach its queues with `-netdev tap,ifname=sifr0,queues=N,vhost=on`. The host side gets
# 10.0.3.1/24; the guest uses 10.0.3.2. No bridge, no NAT, no forwarding: only host <-> guest traffic.
set -eu

DEV=sifr0
HOST_ADDR=10.0.3.1/24

if [ "$(id -u)" -ne 0 ]; then
    echo "run with sudo: sudo $0 $*" >&2
    exit 1
fi

if [ "${1:-}" = "--remove" ]; then
    ip link delete "$DEV" 2>/dev/null && echo "removed $DEV" || echo "$DEV does not exist"
    exit 0
fi

OWNER=${SUDO_USER:-}
if [ -z "$OWNER" ] || [ "$OWNER" = root ]; then
    echo "run through sudo from your own account (SUDO_USER is not set)" >&2
    exit 1
fi

modprobe tun 2>/dev/null || true
modprobe vhost_net 2>/dev/null || true
if ip link show "$DEV" >/dev/null 2>&1; then
    # A VM attached to it would lose its network: refuse instead (xtask holds /tmp/sifrdb-sifr0.lock while one runs).
    attached=$(ip -d link show "$DEV" | awk '{
        for (i = 1; i < NF; i++) if ($i == "numqueues" || $i == "numdisabled") n += $(i + 1)
    } END { print n + 0 }')
    if [ "$attached" -gt 0 ]; then
        echo "$DEV is in use ($attached queues attached, e.g. by a running QEMU): stop that VM first" >&2
        exit 1
    fi
    echo "$DEV already exists; recreating it"
    ip link delete "$DEV"
fi
ip tuntap add dev "$DEV" mode tap multi_queue user "$OWNER"
ip addr add "$HOST_ADDR" dev "$DEV"
ip link set "$DEV" up
echo "created $DEV (multi_queue, owner $OWNER, host $HOST_ADDR, guest 10.0.3.2)"

if [ ! -e /dev/vhost-net ]; then
    echo "note: there is no /dev/vhost-net (module vhost_net); QEMU will run without vhost"
elif ! id -nG "$OWNER" | tr ' ' '\n' | grep -qx "$(stat -c %G /dev/vhost-net)"; then
    echo "note: $OWNER cannot open /dev/vhost-net (group $(stat -c %G /dev/vhost-net)); QEMU will run without vhost"
fi

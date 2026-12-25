#!/bin/sh
set -eu

BINARY=${1:-target/release/heatlog}
LOGIN_USER=${2:-${SUDO_USER:-}}
PREFIX=/usr/local
LIBDIR=/var/lib/heatlog
UNITDIR=/etc/systemd/system
GROUP=heatlog-readers
ACCOUNT=heatlog

if [ "$(id -u)" -ne 0 ]; then
    echo "Run this installer as root (for example: sudo $0 [path-to-heatlog])" >&2
    exit 1
fi
if [ ! -f "$BINARY" ] || [ ! -x "$BINARY" ]; then
    echo "Executable not found: $BINARY" >&2
    echo "Build it first with: cargo build --release" >&2
    exit 1
fi
if [ -e /usr/bin/heatlog ]; then
    echo "/usr/bin/heatlog already exists; refusing to shadow a system package or binary." >&2
    exit 1
fi
if ! command -v systemctl >/dev/null 2>&1 || [ ! -d /run/systemd/system ]; then
    echo "systemctl is required to install the heatlog service" >&2
    exit 1
fi

if ! getent group "$GROUP" >/dev/null; then
    groupadd --system "$GROUP"
fi
if ! getent passwd "$ACCOUNT" >/dev/null; then
    useradd --system --no-create-home --home-dir /nonexistent \
        --shell /usr/sbin/nologin --gid "$GROUP" "$ACCOUNT"
fi

install -d -o root -g root -m 0755 "$PREFIX/bin"
install -o root -g root -m 0755 "$BINARY" "$PREFIX/bin/heatlog"
install -d -o "$ACCOUNT" -g "$GROUP" -m 0750 "$LIBDIR"
install -d -o root -g root -m 0755 "$UNITDIR"
SCRIPT_DIR=$(CDPATH='' cd -- "$(dirname -- "$0")" && pwd)
install -o root -g root -m 0644 "$SCRIPT_DIR/../packaging/heatlog.service" \
    "$UNITDIR/heatlog.service"

systemctl daemon-reload
systemctl enable heatlog.service
if systemctl is-active --quiet heatlog.service; then
    systemctl restart heatlog.service
else
    systemctl start heatlog.service
fi

if [ -n "$LOGIN_USER" ] && [ "$LOGIN_USER" != root ] && getent passwd "$LOGIN_USER" >/dev/null; then
    if ! id -nG "$LOGIN_USER" | tr ' ' '\n' | grep -Fx "$GROUP" >/dev/null; then
        usermod -aG "$GROUP" "$LOGIN_USER"
    fi
    echo "Added $LOGIN_USER to $GROUP; a new login session is needed for access."
fi

cat <<EOF
Heatlog is installed and enabled.
Database files are in $LIBDIR and are readable by members of $GROUP.
To add another user: usermod -aG $GROUP USER
Log out and back in after changing group membership.
EOF

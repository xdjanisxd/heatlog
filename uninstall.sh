#!/bin/sh
set -eu

if [ "$(id -u)" -ne 0 ]; then
    echo "Run as root (for example: sudo sh uninstall.sh)." >&2
    exit 1
fi

if [ -e /usr/bin/heatlog ]; then
    echo "Remove the native Heatlog package using your package manager." >&2
    exit 1
fi
unit=/etc/systemd/system/heatlog.service
if [ ! -f "$unit" ] || ! grep -qx 'ExecStart=/usr/local/bin/heatlog collect' "$unit"; then
    echo "No matching manual Heatlog installation found." >&2
    exit 1
fi
systemctl disable --now heatlog.service
rm -f "$unit" /usr/local/bin/heatlog
systemctl daemon-reload

cat <<'EOF'
Heatlog service and executable removed. History in /var/lib/heatlog was preserved.
The heatlog account and heatlog-readers group were left in place.
EOF

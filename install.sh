#!/bin/sh
set -eu

BASE_URL=https://github.com/xdjanisxd/heatlog/releases/latest/download
case "$(uname -m)" in
    x86_64|amd64) ASSET=heatlog-linux-x86_64.tar.gz ;;
    aarch64|arm64) ASSET=heatlog-linux-aarch64.tar.gz ;;
    *) echo "Heatlog has no release build for $(uname -m)." >&2; exit 1 ;;
esac

if [ "$(uname -s)" != Linux ]; then
    echo "Heatlog's service installer requires Linux." >&2
    exit 1
fi
if ! command -v systemctl >/dev/null 2>&1; then
    echo "A systemd installation is required." >&2
    exit 1
fi
if ! command -v curl >/dev/null 2>&1 || ! command -v sha256sum >/dev/null 2>&1 || ! command -v tar >/dev/null 2>&1; then
    echo "Install curl, sha256sum, and tar, then run this installer again." >&2
    exit 1
fi
LIBC=$(getconf GNU_LIBC_VERSION 2>/dev/null || true)
case "$LIBC" in
    glibc\ *) VERSION=${LIBC#glibc } ;;
    *) echo "Heatlog release builds require glibc 2.35 or newer." >&2; exit 1 ;;
esac
MAJOR=${VERSION%%.*}
MINOR=${VERSION#*.}
MINOR=${MINOR%%.*}
if [ "$MAJOR" -lt 2 ] || { [ "$MAJOR" -eq 2 ] && [ "$MINOR" -lt 35 ]; }; then
    echo "Heatlog release builds require glibc 2.35 or newer (found $VERSION)." >&2
    exit 1
fi

TMP=$(mktemp -d "${TMPDIR:-/tmp}/heatlog-install.XXXXXX")
trap 'rm -rf "$TMP"' EXIT
trap 'exit 1' HUP INT TERM
curl -fL --proto '=https' --tlsv1.2 "$BASE_URL/$ASSET" -o "$TMP/$ASSET"
curl -fL --proto '=https' --tlsv1.2 "$BASE_URL/SHA256SUMS" -o "$TMP/SHA256SUMS"
EXPECTED=$(awk -v name="$ASSET" '$2 == name || $2 == "*" name { print $1; exit }' "$TMP/SHA256SUMS")
case "$EXPECTED" in
    ''|*[!0-9a-fA-F]*) echo "No valid checksum found for $ASSET." >&2; exit 1 ;;
esac
printf '%s  %s\n' "$EXPECTED" "$TMP/$ASSET" | sha256sum -c -

# Reject unexpected archive paths before extracting any files.
if tar -tzf "$TMP/$ASSET" | awk 'BEGIN { bad=0 } /^\// || /(^|\/)\.\.($|\/)/ { bad=1 } END { exit bad }'; then
    :
else
    echo "Release archive contains an unsafe path." >&2
    exit 1
fi
tar -xzf "$TMP/$ASSET" -C "$TMP"
if [ ! -x "$TMP/heatlog" ] || [ ! -f "$TMP/scripts/install.sh" ] || [ ! -f "$TMP/packaging/heatlog.service" ]; then
    echo "Release archive is missing required installer files." >&2
    exit 1
fi

CALLER=${SUDO_USER:-$(id -un)}
if [ "$(id -u)" -eq 0 ]; then
    sh "$TMP/scripts/install.sh" "$TMP/heatlog" "$CALLER"
else
    if ! command -v sudo >/dev/null 2>&1; then
        echo "sudo is required to install the system service." >&2
        exit 1
    fi
    sudo sh "$TMP/scripts/install.sh" "$TMP/heatlog" "$CALLER"
fi

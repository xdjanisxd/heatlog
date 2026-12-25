#!/bin/sh
# Validate native artifacts and exercise the downloader without network or root.
set -eu
dist=$(realpath "${1:?Pass the release directory}")
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
arch=$(uname -m)
case "$arch" in
    x86_64) debarch=amd64 ;;
    aarch64) debarch=arm64 ;;
    *) exit 1 ;;
esac
archive=heatlog-linux-$arch.tar.gz
mkdir "$tmp/archive" "$tmp/rpm" "$tmp/mock"
tar -xzf "$dist/$archive" -C "$tmp/archive"
test -x "$tmp/archive/uninstall.sh"
test "$(dpkg-deb -f "$dist"/*_"$debarch".deb Architecture)" = "$debarch"
dpkg-deb -x "$dist"/*_"$debarch".deb "$tmp/deb"
test "$(rpm --dbpath "$tmp/db" -qp --qf '%{ARCH}' "$dist"/*."$arch".rpm)" = "$arch"
rpm2cpio "$dist"/*."$arch".rpm > "$tmp/pkg.cpio"
(cd "$tmp/rpm" && cpio -idm --quiet < "$tmp/pkg.cpio")
for format in deb rpm; do
    root=$tmp/$format/usr
    grep -qx 'ExecStart=/usr/bin/heatlog collect' "$root/lib/systemd/system/heatlog.service"
    "$root/bin/heatlog" --help >/dev/null
done
"$tmp/archive/heatlog" --help >/dev/null
if readelf -d "$tmp/archive/heatlog" | grep -q libsqlite3; then
    echo "Unexpected runtime dependency on system SQLite" >&2
    exit 1
fi

# Only fake the download and privilege boundary. Use real tar and sha256sum.
cat > "$tmp/mock/curl" <<'MOCK'
#!/bin/sh
set -eu
while [ "$#" -gt 0 ]; do
    case "$1" in
        https://github.com/xdjanisxd/heatlog/releases/latest/download/*) name=${1##*/} ;;
        -o) cp "$fixture/$name" "$2"; exit ;;
    esac
    shift
done
exit 1
MOCK
cat > "$tmp/mock/sudo" <<'MOCK'
#!/bin/sh
set -eu
test "$1" = sh
test -f "$2"
cmp "$3" "$fixture/archive/heatlog"
touch "$fixture/verified"
MOCK
cat > "$tmp/mock/id" <<'MOCK'
#!/bin/sh
case "$1" in -u) echo 1000 ;; -un) echo tester ;; *) exit 1 ;; esac
MOCK
chmod +x "$tmp"/mock/*
export fixture="$tmp" PATH="$tmp/mock:$PATH"
cp "$dist/$archive" "$tmp/"
cp "$dist/SHA256SUMS" "$tmp/"
sh install.sh
test -f "$tmp/verified"
rm "$tmp/verified"
echo corrupted >> "$tmp/$archive"
if sh install.sh >"$tmp/error" 2>&1; then exit 1; fi
test ! -e "$tmp/verified"

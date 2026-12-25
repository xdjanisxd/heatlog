#!/bin/sh
set -eu

usage() {
    echo "Usage: $0 VERSION ARCH BINARY OUTDIR" >&2
    exit 2
}

[ "$#" -eq 4 ] || usage
version=$1
arch=$2
binary=$3
outdir=$4

case "$version" in
    ''|*[!A-Za-z0-9.+~_]*) echo "Invalid package version: $version" >&2; exit 2 ;;
esac
if [ ! -f "$binary" ] || [ ! -x "$binary" ]; then
    echo "Binary must be an executable file: $binary" >&2
    exit 2
fi
case "$binary" in /*) ;; *) echo "BINARY must be an absolute path" >&2; exit 2 ;; esac
command -v dpkg-deb >/dev/null 2>&1 || { echo "dpkg-deb is required" >&2; exit 1; }
command -v rpmbuild >/dev/null 2>&1 || { echo "rpmbuild is required" >&2; exit 1; }
case "$arch" in
    x86_64) deb_arch=amd64; rpm_arch=x86_64 ;;
    aarch64) deb_arch=arm64; rpm_arch=aarch64 ;;
    *) echo "Unsupported architecture: $arch (use x86_64 or aarch64)" >&2; exit 2 ;;
esac

script_dir=$(CDPATH='' cd -- "$(dirname -- "$0")" && pwd)
mkdir -p "$outdir"
outdir=$(CDPATH='' cd -- "$outdir" && pwd)
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT HUP INT TERM

stage="$tmp/root"
mkdir -p "$stage/usr/bin" "$stage/usr/lib/systemd/system" "$stage/DEBIAN"
install -m 0755 "$binary" "$stage/usr/bin/heatlog"
sed 's|^ExecStart=/usr/local/bin/heatlog collect$|ExecStart=/usr/bin/heatlog collect|' \
    "$script_dir/heatlog.service" > "$stage/usr/lib/systemd/system/heatlog.service"
chmod 0644 "$stage/usr/lib/systemd/system/heatlog.service"

cat > "$stage/DEBIAN/control" <<EOF
Package: heatlog
Version: $version
Section: admin
Priority: optional
Architecture: $deb_arch
Depends: adduser, libc6 (>= 2.35), libgcc-s1, systemd
Maintainer: Heatlog maintainers
Description: Linux system resource history collector
 Collects system resource history into a persistent SQLite database.
EOF

cat > "$stage/DEBIAN/preinst" <<'EOF'
#!/bin/sh
set -e
if [ -e /usr/local/bin/heatlog ] || [ -e /etc/systemd/system/heatlog.service ]; then
    echo "A manual Heatlog install exists; remove it before installing the package." >&2
    exit 1
fi
exit 0
EOF
cat > "$stage/DEBIAN/postinst" <<'EOF'
#!/bin/sh
set -e
if ! getent group heatlog-readers >/dev/null; then addgroup --system heatlog-readers; fi
if ! getent passwd heatlog >/dev/null; then
    adduser --system --ingroup heatlog-readers --no-create-home --home /nonexistent \
        --shell /usr/sbin/nologin heatlog
fi
install -d -o heatlog -g heatlog-readers -m 0750 /var/lib/heatlog
if [ -d /run/systemd/system ]; then
    systemctl daemon-reload
    if [ -n "${2:-}" ]; then
        if systemctl is-active --quiet heatlog.service; then systemctl restart heatlog.service; fi
    elif systemctl is-active --quiet heatlog.service; then
        systemctl restart heatlog.service
    else
        systemctl enable --now heatlog.service
    fi
fi
exit 0
EOF
cat > "$stage/DEBIAN/prerm" <<'EOF'
#!/bin/sh
set -e
case "$1" in
    remove|deconfigure)
        if command -v systemctl >/dev/null 2>&1; then
            systemctl disable --now heatlog.service || true
        fi
        ;;
esac
exit 0
EOF
cat > "$stage/DEBIAN/postrm" <<'EOF'
#!/bin/sh
set -e
if command -v systemctl >/dev/null 2>&1; then systemctl daemon-reload || true; fi
# Deliberately retain /var/lib/heatlog on remove and purge.
exit 0
EOF
chmod 0755 "$stage/DEBIAN/preinst" "$stage/DEBIAN/postinst" "$stage/DEBIAN/prerm" "$stage/DEBIAN/postrm"

deb="$outdir/heatlog_${version}_${deb_arch}.deb"
dpkg-deb --build --root-owner-group "$stage" "$deb" >/dev/null

spec="$tmp/heatlog.spec"
cat > "$spec" <<EOF
Name:           heatlog
Version:        $version
Release:        1
Summary:        Linux system resource history collector
License:        LicenseRef-Unknown
BuildArch:      $rpm_arch
Requires:       shadow-utils, systemd, glibc >= 2.35

%description
Collects system resource history into a persistent SQLite database.

%install
mkdir -p %{buildroot}/usr/bin %{buildroot}/usr/lib/systemd/system
install -m 0755 "$binary" %{buildroot}/usr/bin/heatlog
install -m 0644 "$script_dir/heatlog.service" %{buildroot}/usr/lib/systemd/system/heatlog.service
sed -i 's|^ExecStart=/usr/local/bin/heatlog collect$|ExecStart=/usr/bin/heatlog collect|' %{buildroot}/usr/lib/systemd/system/heatlog.service

%pre
if [ -e /usr/local/bin/heatlog ] || [ -e /etc/systemd/system/heatlog.service ]; then
    echo "A manual Heatlog install exists; remove it before installing the package." >&2
    exit 1
fi
getent group heatlog-readers >/dev/null || groupadd -r heatlog-readers
getent passwd heatlog >/dev/null || useradd -r -g heatlog-readers -d /nonexistent -s /sbin/nologin heatlog

%post
install -d -o heatlog -g heatlog-readers -m 0750 /var/lib/heatlog
if [ -d /run/systemd/system ]; then
    systemctl daemon-reload || exit 1
    if [ "\$1" -gt 1 ]; then
        if systemctl is-active --quiet heatlog.service; then systemctl restart heatlog.service || exit 1; fi
    elif systemctl is-active --quiet heatlog.service; then
        systemctl restart heatlog.service || exit 1
    else
        systemctl enable --now heatlog.service || exit 1
    fi
fi

%preun
if [ "\$1" -eq 0 ] && command -v systemctl >/dev/null 2>&1; then
    systemctl disable --now heatlog.service || :
fi

%postun
if command -v systemctl >/dev/null 2>&1; then systemctl daemon-reload || :; fi
# Keep persistent history on package removal and purge.

%files
%attr(0755,root,root) /usr/bin/heatlog
%attr(0644,root,root) /usr/lib/systemd/system/heatlog.service
EOF

rpmdir="$tmp/rpmbuild"
mkdir -p "$rpmdir/BUILD" "$rpmdir/BUILDROOT" "$rpmdir/RPMS" "$rpmdir/SOURCES" "$rpmdir/SPECS" "$rpmdir/SRPMS"
cp "$spec" "$rpmdir/SPECS/heatlog.spec"
mkdir -p "$tmp/db"
rpmbuild --define "_topdir $rpmdir" --define "_tmppath $tmp" --define "_dbpath $tmp/db" \
    -bb "$rpmdir/SPECS/heatlog.spec" >/dev/null
rpmfile=$(find "$rpmdir/RPMS" -type f -name "heatlog-$version-1.*.rpm" -print -quit)
[ -n "$rpmfile" ] || { echo "rpmbuild did not produce an RPM" >&2; exit 1; }
cp "$rpmfile" "$outdir/heatlog-${version}.${rpm_arch}.rpm"

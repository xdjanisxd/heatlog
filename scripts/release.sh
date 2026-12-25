#!/bin/sh
# Run from the repository root on each native Linux builder.
set -eu
version=${1:?Usage: scripts/release.sh VERSION}
arch=$(uname -m)
out=target/dist
cargo build --locked --release --features bundled-sqlite
mkdir -p "$out"
binary=$PWD/target/release/heatlog
packaging/build-native.sh "$version" "$arch" "$binary" "$out"
tar -czf "$out/heatlog-linux-$arch.tar.gz" scripts/install.sh packaging/heatlog.service uninstall.sh -C target/release heatlog
(cd "$out" && sha256sum -- *.tar.gz *.deb *.rpm > SHA256SUMS)

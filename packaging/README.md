# Linux installation

Build the release binary with `cargo build --release`, then run
`sudo scripts/install.sh`. You can pass a different executable path as the
first argument. The installer creates the system account `heatlog`, the
reader group `heatlog-readers`, `/var/lib/heatlog`, and a systemd service.

The collector runs as `heatlog` with umask `0027`. Database directories are
created with owner `heatlog`, group `heatlog-readers`, and mode `0750`; SQLite
files created under that umask are normally `0640`. Add users who need history
access with `sudo usermod -aG heatlog-readers USER`, then start a new login
session. Do not change the directory to group-writable: the group is intended
for read-only history access. The collector uses persistent SQLite WAL mode;
the database and its live `-wal` and `-shm` sidecars are created with the
readers group and group-readable permissions. The readers group does not get
write access to the database directory or files.

The service has no Linux capabilities. This keeps privileges narrow, but means
process visibility depends on the host's procfs mount and security policy.
With `hidepid` or restrictive LSM policy, some process details may be absent;
the collector should report partial samples where its implementation detects
unreadable procfs entries. Per-process disk I/O additionally depends on access
to `/proc/<pid>/io`; the service account may be unable to read counters for
some processes, so those disk measurements can be unavailable. The unit uses systemd filesystem and kernel
hardening, and grants writes only to `/var/lib/heatlog`.

Inspect service status with `systemctl status heatlog` and logs with
`journalctl -u heatlog`. The manual installer restarts a running collector.
Use `sudo ./uninstall.sh` for manual installations or remove the native package
through its package manager. Both methods leave existing recordings in place.

## Native packages

Build both native package formats with
`packaging/build-native.sh VERSION x86_64 /absolute/path/to/heatlog OUTDIR`
or use `aarch64` for ARM64. The output names are
`heatlog_VERSION_amd64.deb` / `heatlog-VERSION.x86_64.rpm` (or `arm64` /
`aarch64`). Ubuntu 22.04 build runners need `dpkg-deb` and `rpmbuild`;
`dpkg-deb` is supplied by `dpkg`, and `rpmbuild` by `rpm`/`rpm-build`.
The resulting binaries need glibc 2.35 or newer. SQLite is bundled in the
binary.

Packages install the executable in `/usr/bin`, with the service running as
the same `heatlog` account and `heatlog-readers` group used by the manual
installer. They preserve `/var/lib/heatlog` on removal and upgrades. Remove a
manual install before installing a package because both use the
`heatlog.service` unit and database.

## Release process

From a clean checkout on an Ubuntu 22.04 builder with Rust, dpkg, rpm, cpio
and binutils installed, run the following for the current architecture.

```sh
scripts/release.sh 0.1.0
tests/release.sh target/dist
(cd target/dist && sha256sum -c SHA256SUMS)
```

Use the Linux release workflow's manual trigger for a dry run on both
architectures. It tests package contents, checksum rejection and the DEB and
manual service lifecycle on disposable runners. RPM installation still needs
a Fedora host for full service validation.

To publish, set the version in Cargo.toml, refresh Cargo.lock, and push a
matching tag such as `v0.1.0` on the release commit. After both builds pass,
the workflow attaches all six files and one combined SHA256SUMS to the GitHub
release. Keep the installer on the master branch compatible with the latest
published archive.

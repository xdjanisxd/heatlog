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
`journalctl -u heatlog`. Remove the service with `systemctl disable --now
heatlog`; package removal is intentionally left to the administrator so the
recorded history is not deleted implicitly.

After installing an updated binary over an active service, restart the
collector with `sudo systemctl restart heatlog` to run the new version.

## Validation evidence

`sh -n scripts/install.sh` passes. The unit passed `systemd-analyze verify`
against a temporary root containing the built executable and the required
systemd target units. The system install, boot-time collection and access as a member of the installed readers group are pending a test on the target machine. After a boot, use `journalctl -b -u heatlog` to see when the service started. A member of `heatlog-readers` can then query an interval between service startup and the first login with `heatlog at`.

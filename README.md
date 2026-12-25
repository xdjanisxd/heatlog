# Heatlog

Heatlog shows which applications contributed to a historical CPU peak on Linux. A single collector reads system, process, and network counters every five seconds. Queries and the terminal interface use the recorded history.

## Install on Linux

Release packages support x86_64 and ARM64 Linux with glibc 2.35+, systemd,
and mounted `/proc` and `/sys`. They include SQLite. If there is no
[release](https://github.com/xdjanisxd/heatlog/releases/latest) for your
system yet, [build from source](#install-from-source-on-linux).

### Quick install or upgrade

Run as your regular user with curl, tar, sha256sum and sudo available.

```sh
curl -fsSL https://raw.githubusercontent.com/xdjanisxd/heatlog/master/install.sh | sh
```

The [installer](install.sh) downloads the latest archive for your CPU, checks
it against the release's `SHA256SUMS`, then uses sudo to install under
`/usr/local/bin`, enable the collector and add you to `heatlog-readers`.
The checksum detects damaged downloads. It relies on the same GitHub release
as the archive. To inspect the files first, download the archive and
`SHA256SUMS` into an empty directory, then run the following commands.

```sh
sha256sum --ignore-missing -c SHA256SUMS &&
  tar -xzf "heatlog-linux-$(uname -m).tar.gz" &&
  sudo scripts/install.sh ./heatlog
```

### Debian, Ubuntu and Fedora packages

Download **one** matching package and `SHA256SUMS` from the same release
into an empty directory. Use `amd64` (DEB) or `x86_64` (RPM) for Intel/AMD
machines, and `arm64` (DEB) or `aarch64` (RPM) for ARM64.

```sh
# Debian / Ubuntu
sha256sum --ignore-missing -c SHA256SUMS && sudo apt install ./heatlog_*.deb

# Fedora
sha256sum --ignore-missing -c SHA256SUMS && sudo dnf install ./heatlog-*.rpm
```

Packages install to `/usr/bin` and start the service. Grant your account
access after package installation with `sudo usermod -aG heatlog-readers "$USER"`.

### Check the installation

Log out and back in for the group change to take effect. Allow about 10
seconds for the first recording.

```sh
systemctl is-active heatlog.service
heatlog peaks --limit 1
heatlog tui
```

### Remove or switch installation methods

Remove the current installation before switching between the script and a
native package. All methods preserve history in `/var/lib/heatlog`, the service
account and the readers group. Choose the command for your installation.

```sh
# Quick install or source install
curl -fsSL https://raw.githubusercontent.com/xdjanisxd/heatlog/master/uninstall.sh | sudo sh
# Debian / Ubuntu
sudo apt remove heatlog
# Fedora
sudo dnf remove heatlog
```

## Install from source on Linux

### 1. Install the prerequisites

| Requirement | What you need it for |
| --- | --- |
| Linux with `/proc` and `/sys` mounted | The collector reads kernel counters and hardware information. |
| [Git](https://git-scm.com/install/linux), curl and CA certificates | Download the source and the Rust installer over HTTPS. |
| C compiler, `pkg-config` and [SQLite](https://www.sqlite.org/download.html) 3.35+ development files | Build Heatlog and link it to the system SQLite library. |
| [Rust and Cargo](https://rust-lang.org/tools/install/) 1.88+ | Compile the project. The code uses [Rust 2024 let chains](https://blog.rust-lang.org/2025/06/26/Rust-1.88.0/). |
| Running systemd and sudo access | Install the system service and start collecting at boot. You can also [try Heatlog as a regular user](#try-heatlog-without-installing-the-service). |

Choose the commands for your distribution. Use a release that provides SQLite 3.35 or newer, such as Debian 12+ or Ubuntu 22.04+.

**Debian / Ubuntu**

```sh
sudo apt update
sudo apt install git curl ca-certificates build-essential pkg-config libsqlite3-dev
```

**Fedora**

```sh
sudo dnf install git curl ca-certificates gcc pkgconf-pkg-config sqlite-devel
```

### 2. Install Rust and Cargo

Run the official rustup installer as your regular user and choose the default installation. If you already use rustup, run `rustup update stable` instead.

```sh
curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh
. "$HOME/.cargo/env"
```

Check the toolchain and SQLite versions before building.

```sh
rustc --version
cargo --version
pkg-config --modversion sqlite3
```

### 3. Download and build Heatlog

Run these commands as your regular user. Cargo downloads the Rust dependencies listed in `Cargo.lock` on the first build.

```sh
git clone https://github.com/xdjanisxd/heatlog.git
cd heatlog
cargo build --release --locked
./target/release/heatlog --help
```

### 4. Install the service

From the repository root, run the installer and grant your login account read access to the history.

```sh
sudo scripts/install.sh
systemctl is-active heatlog.service
```

The installer copies Heatlog to `/usr/local/bin/heatlog`, creates the `heatlog` service account and `/var/lib/heatlog` data directory, and starts the collector now and at boot. The status command should print `active`. If startup fails, inspect the logs with `sudo journalctl -u heatlog.service -n 50`. [Service account and access permissions](packaging/README.md)

### 5. Verify the first recording

**Log out and back in** so your session picks up the new group. Run these commands as your regular user after the collector has been running for about 10 seconds.

```sh
id -nG
heatlog peaks --limit 1
heatlog tui
```

Look for `heatlog-readers` in the group list and a timestamped CPU interval in the query output. Press `q` to exit the terminal interface.

### Try Heatlog without installing the service

After building, run the collector from the repository root in one terminal. Your account’s permissions may limit which process details are available.

```sh
export HEATLOG_DATA_DIR="$(mktemp -d)"
./target/release/heatlog collect
```

Wait about 10 seconds, then press Ctrl+C to stop collection. In the same terminal, query the temporary history.

```sh
./target/release/heatlog peaks --limit 1
./target/release/heatlog tui
unset HEATLOG_DATA_DIR
```

## Inspect a historical CPU peak

```sh
heatlog peaks --since yesterday --limit 10
heatlog at "2026-12-09 14:32:10"
heatlog at "2026-12-09 14:32:10" --by process
heatlog tui
```

`peaks` ranks intervals by average CPU usage. You can pass the end time from the output to the `at` command, including fractional seconds. The interval excludes its start and includes its end. Commands use local time. On days when clocks move back, the same local time can occur twice. Specify such a time with a UTC offset, for example `2026-10-25T02:30:00+02:00`.

| Metric | Description |
| --- | --- |
| CPU | The capacity of all cores is 100%. If total CPU is 70% and an application contributes 42 pp, that application used 42 percentage points of the machine's capacity. |
| Unattributed CPU | The difference between system CPU counters and those of measurable processes. This includes interrupt time and processes that have exited. Small negative differences can occur because process scans and system counter readings happen at different times. |
| RAM | System usage is `MemTotal − MemAvailable`. For processes, Heatlog shows RSS at the end of the interval. Shared pages can appear more than once in the total RSS. |
| Network | The change in each interface's RX/TX bytes is divided by the actual sampling duration. Physical interfaces, VPNs, and loopback are shown on separate rows. |
| Disk | Read and write rates for all hardware-attached disks are shown in B/s. Partitions and virtual layers are excluded from the total. [Linux disk statistics](https://docs.kernel.org/admin-guide/iostats.html) |
| Memory pressure | `Some` is the percentage of the interval during which at least one task waited for memory. `Full` is the percentage during which all non-idle tasks waited for memory at the same time. [Linux PSI](https://docs.kernel.org/accounting/psi.html) |

Applications are grouped by the device and inode numbers of their executable files. Processes whose executable identity cannot be read are grouped by name and marked `[name only]`. `--by process` expands the same measurements to the PID level. Command-line arguments are not recorded.

The collector establishes counter baselines on its first read. A restart, suspend, skipped sample, or counter reset can leave a gap in the recorded history. A missing process or interface measurement is shown as partial coverage. A process that starts and exits between scans cannot be identified.

## Terminal interface

Heatlog starts **PAUSED** at the newest recorded interval. Press Space to jump to the latest sample and follow new records in **LIVE** mode. Space pauses again. Time navigation pauses live updates. Press `?` for scrollable help and `q` to quit.

| Key | Action |
| --- | --- |
| `0` | Return to the overview and restore its sort order. |
| `1` / `2` | Expand CPU or RAM history and sort by that measurement, highest first. |
| `3` / `4` | Expand disk read/write or network RX/TX. Network view starts at the interface list. |
| `n` / `N` | Jump to the next or previous local peak in the loaded window. |
| Left / Right, `h` / `l` | Move between samples or zoomed columns. Page Up/Down changes pages. Home selects the first loaded sample and End loads the latest records. |
| Up / Down, `k` / `j` | Scroll the interval report. Press `o` to return to the default report layout. |
| `p` | Switch between applications and individual processes. |
| `s` / `r` | Cycle through CPU, RAM, disk read, disk write and name, or reverse the order. |
| Enter | Open the row selector. Move with Up/Down or `k`/`j`, then press Enter for details. Esc goes back one level. |
| `?` | Open or close help. Esc also closes it. Live updates wait while a panel is open. |

CPU and RAM charts use independent visible ranges. Press `a` to switch between automatic scaling and 0–100%. The bars turn yellow at 75% and red at 90% based on the actual reading. Cyan and a triangle mark the selection. Short terminals use compact graphs. Disk and network plots scale each direction to its visible maximum. Network graphs use the busiest non-loopback interface per reading, which can change over time. The temperature and measurements without data show `—`, gaps in charts show dots, and `0 B/s` is a measured zero. An asterisk marks partial counters. Per-process disk I/O depends on access to `/proc/<pid>/io`.

Peak navigation uses CPU in the overview, RAM in RAM view, and the sum of both directions in disk or network view. It looks for a rise followed by a fall in the raw samples. A flat peak selects its first sample. Missing measurements and window boundaries cannot establish a peak. Use Page Up/Down to search another window.

- Press `g` to go to a time. `14:30` uses the local date of the selected record. Specify another date with `2026-12-09 14:30`, or use RFC 3339 format to provide an explicit time zone. If no interval covers the entered time, the nearest record opens.
- Press `/` to search application names in the selected interval. An empty search lists all applications. Press `Enter` to show the results, use the up/down arrow keys to select one, then press `Enter` to pin it. The pinned application's CPU and RAM history appears on the timeline, with the selected column highlighted in cyan. The selected reading and chart scale appear below the chart. Pinned RAM shows the sum of process RSS in MB (1,000,000 bytes) and its percentage of system RAM. Press `u` to unpin it.
- Press `-` to move from the sample view to 10-minute, 1-hour, and 24-hour views. Press `+` to zoom in. In wider views, each column shows the peak measurements in its time slot. Moving to a column with the left/right arrow keys also selects the record with the highest value of the active peak metric in that column.

## Retention and validation

Each interval is written in a single transaction to the SQLite file for the UTC day of its end time. At startup and when the day changes, the collector retains today and the previous six UTC days. Each day's data can be read independently. Process identities and unchanged measurements are reused. If a write fails because the disk is full, the transaction is rolled back and the collector retries on the next interval.

To try Heatlog with a separate data directory, set the same `HEATLOG_DATA_DIR` value for the collector and query commands. Only one collector can run per directory.

```sh
cargo test --locked
HEATLOG_BIN=target/release/heatlog python3 tests/acceptance.py
HEATLOG_BIN=target/debug/heatlog python3 tests/tui_smoke.py
python3 scripts/measure.py target/release/heatlog
```

The TUI smoke check starts a real collector and the TUI in a private temporary data directory through a pseudo-terminal. It needs about 40 seconds and does not read or modify installed history.

The last command runs a 30-minute measurement in a temporary directory. It reports CPU cost relative to one core, peak RSS, process count, scan duration, missed intervals, and estimated disk usage over seven days. [Validation and measurement results](docs/validation.md)

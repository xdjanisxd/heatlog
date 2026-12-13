# Validation

In a Linux desktop test on December 9, 2026, CPU usage from a controlled Python process remained available in history after the process exited and the collector restarted.

| Measurement | Recorded value |
| --- | --- |
| Local interval end | 2026-12-09 10:36:00.775186 |
| Total CPU | 8.45% |
| Load process contribution | 6.27 percentage points |
| Process | PID 440066, `hl-440066`, `/usr/bin/python3.13` |
| Process RSS | 9.26 MiB |
| Coverage | Partial |
| Restart gap | 10:36:00.775186 – 10:36:05.988397 |

After the restart, `peaks` listed the same interval. `at` showed the application, while `at --by process` showed the PID and its contribution. This test used a desktop user and a temporary history directory.

Rust tests cover CPU and network counters, RAM units, PID reuse, executable identity, missing intervals, daily storage, and UTC retention boundaries. A failed transaction at the SQLite capacity limit followed by a successful write was tested. In the latest version, the collector was confirmed to write a new interval while an open read-only WAL transaction retained its older view. The TUI was tested with historical SQLite records in an 80×24 terminal.

The systemd unit was checked with `systemd-analyze verify`. System installation on the target machine, reader group access, and records collected before the first login were left for user testing.

## Resource measurement

`scripts/measure.py` runs a single collector on a real desktop for 30 minutes. CPU usage is the sum of the process's user and kernel CPU time divided by elapsed time. RSS is the peak value reported by Linux. Disk usage is estimated from the SQLite database and sidecar file sizes in a directory that starts empty. The estimate varies with the processes and workload. The evaluation targets are less than 1% of one CPU core and peak RSS below 25 MiB with up to 500 processes.

The output of the started desktop measurement will be saved to `docs/desktop-measurement.json` when it completes.

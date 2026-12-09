#!/usr/bin/env python3
"""Black-box acceptance checks for a built heatlog binary.

Run with HEATLOG_BIN=/path/to/heatlog python3 tests/acceptance.py.
The test uses an isolated data directory and never requires installation.
"""
from __future__ import annotations

import os
import pathlib
import re
import signal
import sqlite3
import subprocess
import tempfile
import time
from datetime import datetime, timedelta, timezone

BIN = pathlib.Path(os.environ.get("HEATLOG_BIN", "target/debug/heatlog")).resolve()


def run(args: list[str], data_dir: pathlib.Path, *, timeout: float = 10) -> subprocess.CompletedProcess[str]:
    env = os.environ.copy()
    env["HEATLOG_DATA_DIR"] = str(data_dir)
    return subprocess.run([str(BIN), *args], env=env, text=True, capture_output=True, timeout=timeout)


def require(condition: bool, message: str) -> None:
    if not condition:
        raise AssertionError(message)


def parse_peak_times(output: str) -> list[str]:
    # peaks rows render local interval end after the percentage, for example:
    # "25.00%  2026-12-09 14:32:10.123456  ..."
    return re.findall(r"\d+(?:\.\d+)?%\s+(\d{4}-\d\d-\d\d \d\d:\d\d:\d\d(?:\.\d+)?)", output)


def main() -> None:
    require(BIN.is_file(), f"binary not found: {BIN}")
    with tempfile.TemporaryDirectory(prefix="heatlog-acceptance-") as td:
        data = pathlib.Path(td)
        today = datetime.now(timezone.utc).date()
        retained = data / f"{today - timedelta(days=6)}.sqlite3"
        expired = data / f"{today - timedelta(days=7)}.sqlite3"
        for path in (retained, expired):
            with sqlite3.connect(path):
                pass

        env = os.environ.copy()
        env["HEATLOG_DATA_DIR"] = str(data)
        collector = subprocess.Popen([str(BIN), "collect"], env=env, text=True,
                                     stdout=subprocess.PIPE, stderr=subprocess.PIPE)
        try:
            deadline = time.monotonic() + 22
            while time.monotonic() < deadline:
                if collector.poll() is not None:
                    out, err = collector.communicate()
                    raise AssertionError(f"collect exited early ({collector.returncode}): {out}\n{err}")
                if (data / f"{datetime.now(timezone.utc).date()}.sqlite3").exists():
                    # Allow multiple 5-second intervals, not just DB initialization.
                    time.sleep(11)
                    break
                time.sleep(0.2)
            else:
                raise AssertionError("collector did not create a UTC-day SQLite file")
            require(retained.exists(), "retention removed the six-day-old partition")
            require(not expired.exists(), "retention kept the seven-day-old partition")

            # The workload queries below use completed interval endpoints taken
            # from `peaks`, avoiding a race with the next five-second sample.

            # Set a distinctive Linux comm name and burn CPU. Query a completed
            # interval in the middle of the event while the process is still alive.
            workload_code = (
                "import os,ctypes; libc=ctypes.CDLL(None); "
                "libc.prctl.argtypes=[ctypes.c_int,ctypes.c_char_p,ctypes.c_ulong,ctypes.c_ulong,ctypes.c_ulong]; "
                "libc.prctl(15,('hl-'+str(os.getpid())).encode(),0,0,0); exec('while True: pass')"
            )
            p = subprocess.Popen(["python3", "-c", workload_code])
            workload_pid = p.pid
            workload_name = f"hl-{workload_pid}"
            executable = pathlib.Path(f"/proc/{workload_pid}/exe").resolve()
            process_started = datetime.now().astimezone()
            try:
                # Let two full collection periods complete while the process is
                # alive, then select a real peak interval from the event window.
                time.sleep(12)
                peaks = run(["peaks", "--since", "yesterday", "--limit", "10"], data)
                require(peaks.returncode == 0, f"peaks failed during workload: {peaks.stderr or peaks.stdout}")
                peak_times = parse_peak_times(peaks.stdout)
                require(peak_times, f"peaks had no parseable interval rows: {peaks.stdout}")
                now = datetime.now().astimezone()
                candidates = []
                for value in peak_times:
                    t = datetime.strptime(value, "%Y-%m-%d %H:%M:%S.%f" if "." in value else "%Y-%m-%d %H:%M:%S")
                    t = t.replace(tzinfo=process_started.tzinfo)
                    if process_started <= t <= now:
                        candidates.append(value)
                require(candidates, "peaks did not include a completed interval after workload startup")

                # Use the exact interval end printed by peaks. Choose a row that
                # names our PID and has a positive machine-wide CPU contribution.
                positive = re.compile(r"(?<![\d.])(?:[1-9]\d*(?:\.\d+)?|0\.(?:0*[1-9]\d*))\s+pp\b")
                selected_time = None
                selected_peak_line = ""
                selected_process_line = ""
                for value in candidates:
                    result = run(["at", value, "--by", "process"], data)
                    require(result.returncode == 0, f"workload at failed: {result.stderr or result.stdout}")
                    pid_lines = [line for line in result.stdout.splitlines()
                                 if re.search(rf"\bPID\s+{workload_pid}\b", line)]
                    matches = [line for line in pid_lines if positive.search(line) and workload_name in line]
                    if matches:
                        selected_time = value
                        selected_process_line = matches[0].strip()
                        selected_peak_line = next(line.strip() for line in peaks.stdout.splitlines() if value in line)
                        break
                require(selected_time is not None,
                        f"no completed workload interval showed positive CPU for PID {workload_pid}: {peaks.stdout}")
                app_at = run(["at", selected_time], data)
                require(app_at.returncode == 0, f"application query failed: {app_at.stderr or app_at.stdout}")
                require(str(executable) in app_at.stdout,
                        f"application grouping did not match workload executable {executable}: {app_at.stdout}")
            finally:
                p.terminate()
                p.wait(timeout=5)

            # Stop the collector, leave a deliberate gap, and restart against the
            # same history. A query inside that gap should be reported as a gap.
            collector.send_signal(signal.SIGTERM)
            collector.wait(timeout=10)
            require(collector.returncode == 0, f"collector did not stop cleanly: {collector.returncode}")
            gap_time = datetime.now().astimezone() + timedelta(seconds=1)
            time.sleep(2)
            collector = subprocess.Popen([str(BIN), "collect"], env=env, text=True,
                                         stdout=subprocess.PIPE, stderr=subprocess.PIPE)
            time.sleep(6)
            require(collector.poll() is None, "collector exited after restart")
            gap = run(["at", gap_time.strftime("%Y-%m-%d %H:%M:%S.%f")], data)
            require(gap.returncode == 0, f"gap query failed: {gap.stderr or gap.stdout}")
            require("gap" in gap.stdout.lower() and "collector start or restart" in gap.stdout.lower(),
                    f"query inside stopped interval did not report the expected restart gap: {gap.stdout}")

            # Re-run peaks after restart, then query the same completed event
            # interval to verify history and process identity persisted.
            restarted_peaks = run(["peaks", "--since", "yesterday", "--limit", "10"], data)
            require(restarted_peaks.returncode == 0 and restarted_peaks.stdout.strip(),
                    f"peaks failed after restart: {restarted_peaks.stderr or restarted_peaks.stdout}")
            require(selected_time in restarted_peaks.stdout,
                    "workload peak was not present in peaks after collector restart")
            restarted_query = run(["at", selected_time, "--by", "process"], data)
            require(restarted_query.returncode == 0,
                    f"historical at failed after restart: {restarted_query.stderr or restarted_query.stdout}")
            require(workload_name in restarted_query.stdout and
                    any(positive.search(line) and re.search(rf"\bPID\s+{workload_pid}\b", line)
                        for line in restarted_query.stdout.splitlines()),
                    "controlled workload history, positive CPU, or PID/name identity was lost after restart")
            app_after_restart = run(["at", selected_time], data)
            require(app_after_restart.returncode == 0 and str(executable) in app_after_restart.stdout,
                    f"application executable grouping was lost after restart: {app_after_restart.stdout}")
            collector.send_signal(signal.SIGTERM)
            collector.wait(timeout=10)
            require(collector.returncode == 0, "restarted collector did not stop cleanly")
            gap_reason = gap.stdout.strip()
            print(f"example: {selected_peak_line}; {selected_process_line}; restart gap: {gap_reason}")

            utc_today = datetime.now(timezone.utc).strftime("%Y-%m-%d.sqlite3")
            require((data / utc_today).exists(), f"expected UTC partition {utc_today}")
        finally:
            if collector.poll() is None:
                collector.send_signal(signal.SIGTERM)
                try:
                    collector.wait(timeout=10)
                except subprocess.TimeoutExpired:
                    collector.kill()
                    collector.wait()

    print("acceptance checks passed")


if __name__ == "__main__":
    main()

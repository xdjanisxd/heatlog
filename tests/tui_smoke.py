#!/usr/bin/env python3
"""PTY smoke check for the interactive TUI using an isolated live collector.

Run with HEATLOG_BIN=target/debug/heatlog python3 tests/tui_smoke.py.
Only Python's standard library is used; all history stays in a temporary dir.
"""
from __future__ import annotations

import fcntl
import os
import pathlib
import pty
import re
import select
import signal
import sqlite3
import struct
import subprocess
import tempfile
import termios
import time
import tty
from datetime import datetime, timezone

BIN = pathlib.Path(os.environ.get("HEATLOG_BIN", "target/debug/heatlog")).resolve()
FRAME = b"\x1b[H\x1b[J"
ANSI = re.compile(rb"\x1b(?:\[[0-?]*[ -/]*[@-~]|\][^\x07]*(?:\x07|\x1b\\))")
RANGE = re.compile(r"([A-Z][a-z]{2} \d{2} \d{2}:\d{2}:\d{2})\s+–\s+([A-Z][a-z]{2} \d{2} \d{2}:\d{2}:\d{2})")


def require(ok: bool, message: str) -> None:
    if not ok:
        raise AssertionError(message)


class Screen:
    def __init__(self, fd: int):
        self.fd = fd
        self.raw = bytearray()

    def read_for(self, seconds: float) -> str:
        deadline = time.monotonic() + seconds
        while time.monotonic() < deadline:
            ready, _, _ = select.select([self.fd], [], [], min(0.2, deadline - time.monotonic()))
            if not ready:
                continue
            try:
                data = os.read(self.fd, 65536)
            except OSError:
                break
            if not data:
                break
            self.raw.extend(data)
        start = self.raw.rfind(FRAME)
        frame = bytes(self.raw[start + len(FRAME):] if start >= 0 else self.raw)
        frame = ANSI.sub(b"", frame.replace(b"\x1b[E", b"\n"))
        return frame.decode("utf-8", errors="replace")

    def send(self, key: bytes, settle: float = 0.25) -> str:
        os.write(self.fd, key)
        return self.read_for(settle)

    def resize(self, columns: int, rows: int) -> str:
        self.raw.clear()
        fcntl.ioctl(self.fd, termios.TIOCSWINSZ, struct.pack("HHHH", rows, columns, 0, 0))
        view = self.read_for(0.6)
        require(FRAME in self.raw, f"no redraw after resize to {columns}×{rows}: {view}")
        require(len(view.splitlines()) <= rows, f"view exceeds {rows} rows: {view}")
        return view


def frame_count(data: pathlib.Path) -> int:
    count = 0
    for path in data.glob("*.sqlite3"):
        try:
            with sqlite3.connect(f"file:{path}?mode=ro", uri=True, timeout=1) as db:
                count += db.execute("SELECT count(*) FROM frames WHERE end_us IS NOT NULL").fetchone()[0]
        except sqlite3.Error:
            # The collector may be creating or rotating a partition during this read.
            continue
    return count


def wait_until(predicate, timeout: float, message: str) -> None:
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        if predicate():
            return
        time.sleep(0.2)
    raise AssertionError(message)


def shown_through(view: str) -> str:
    match = RANGE.search(view)
    require(match is not None, f"history range is not visible: {view}")
    return match.group(2)


def status(view: str) -> str:
    first_line = view.splitlines()[0] if view.splitlines() else ""
    return "LIVE" if "LIVE" in first_line.upper() else "PAUSED" if "PAUSED" in first_line.upper() else ""


def create_report_history(data: pathlib.Path) -> None:
    """Seed a CPU peak and both measured zero and unavailable process I/O."""
    data.mkdir(parents=True, exist_ok=True)
    # Keep the three contiguous samples in one UTC partition even near midnight.
    noon = datetime.now(timezone.utc).replace(hour=12, minute=0, second=0, microsecond=0)
    start_us = int(noon.timestamp()) * 1_000_000
    day = noon.strftime("%Y-%m-%d")
    db_path = data / f"{day}.sqlite3"
    with sqlite3.connect(db_path) as db:
        db.executescript("""
            CREATE TABLE frames (
                id INTEGER PRIMARY KEY, start_us INTEGER NOT NULL, end_us INTEGER NOT NULL,
                reason TEXT, epoch INTEGER, elapsed_us INTEGER, total_ticks INTEGER,
                busy_ticks INTEGER, ram_used INTEGER, ram_total INTEGER, partial INTEGER,
                scan_us INTEGER, process_count INTEGER
            );
            CREATE TABLE processes (
                id INTEGER PRIMARY KEY, boot TEXT NOT NULL, pid INTEGER NOT NULL,
                start_ticks INTEGER NOT NULL, name TEXT NOT NULL, exe TEXT NOT NULL,
                file_id TEXT NOT NULL
            );
            CREATE TABLE changes (
                epoch INTEGER NOT NULL, proc INTEGER NOT NULL, frame INTEGER NOT NULL,
                cpu INTEGER, rss INTEGER, disk_read_bytes INTEGER, disk_write_bytes INTEGER,
                PRIMARY KEY(epoch,proc,frame)
            ) WITHOUT ROWID;
            CREATE TABLE interfaces (
                frame INTEGER NOT NULL, name TEXT NOT NULL, rx INTEGER, tx INTEGER,
                PRIMARY KEY(frame,name)
            ) WITHOUT ROWID;
            CREATE TABLE frame_metrics (
                frame INTEGER PRIMARY KEY, disk_read_bytes INTEGER, disk_write_bytes INTEGER,
                memory_some_us INTEGER, memory_full_us INTEGER, cpu_temp_milli_c INTEGER
            ) WITHOUT ROWID;
        """)
        for frame, busy in enumerate((100, 900, 100), start=1):
            end_us = start_us + 5_000_000
            db.execute(
                "INSERT INTO frames VALUES(?,?,?,NULL,1,5000000,1000,?,104857600,1073741824,1,1000,2)",
                (frame, start_us, end_us, busy),
            )
            db.execute("INSERT INTO frame_metrics VALUES(?,0,0,0,0,NULL)", (frame,))
            start_us = end_us
        db.executemany(
            "INSERT INTO processes VALUES(?,?,?,?,?,?,?)",
            [
                (1, "smoke-boot", 101, 1, "zeroProc", "/opt/app-zero", "app-zero-id"),
                (2, "smoke-boot", 102, 1, "missingProc", "/opt/app-missing", "app-missing-id"),
            ],
        )
        db.executemany(
            "INSERT INTO changes VALUES(1,?,1,?,?,?,?)",
            [
                (1, 60, 1048576, 0, 0),
                (2, 40, 2097152, None, None),
            ],
        )


def check_navigation(screen: Screen) -> None:
    help_view = screen.send(b"?")
    require("Help" in help_view and "peak" in help_view.lower(), f"missing keyboard help: {help_view}")
    compact = screen.resize(40, 12)
    require("Help" in compact, f"help disappeared on resize: {compact}")
    require(screen.send(b"j") != compact, "short help did not scroll")
    overview = screen.send(b"\x1b", 0.5)
    require("Heatlog" in overview, f"Esc did not dismiss help: {overview}")
    for columns, rows in [(120, 30), (160, 45), (80, 24)]:
        resized = screen.resize(columns, rows)
        require("app-zero" in resized and "app-missing" in resized,
                f"resize to {columns}×{rows} lost the table: {resized}")

    for key, label in [(b"1", "CPU"), (b"2", "RAM"), (b"3", "Disk"),
                       (b"4", "Network"), (b"0", "Overview")]:
        view = screen.send(key)
        require(label in view.splitlines()[0], f"{key} did not switch to {label}: {view}")
        if key == b"2":
            require(view.index("app-missing") < view.index("app-zero"),
                    f"RAM focus did not put the largest application first: {view}")
    require(view.index("app-zero") < view.index("app-missing"),
            f"overview did not restore CPU ordering: {view}")

    previous = screen.send(b"N")
    require("90.00%" in previous, f"N missed the CPU peak: {previous}")
    require("No previous peak" in screen.send(b"N"), "expected the start of peak history")
    screen.send(b"h")
    following = screen.send(b"n")
    require("90.00%" in following, f"n missed the CPU peak: {following}")
    require("No next peak" in screen.send(b"n"), "expected the end of peak history")
    screen.send(b"l")

    query = screen.send(b"/?01234nN")
    require("Find" in query and "?01234nN" in query, f"shortcuts intercepted search text: {query}")
    screen.send(b"\x1b", 0.5)

    rows = screen.send(b"\r")
    require("app-zero" in rows and "app-missing" in rows and "Enter" in rows,
            f"Enter did not open application selection: {rows}")
    details = screen.send(b"\x1b[B\r")
    require("Selected application" in details and "/opt/app-missing" in details and "—" in details,
            f"down arrow and Enter lost the selected application's identity or I/O: {details}")
    rows = screen.send(b"\x1b", 0.5)
    require("app-zero" in rows and "app-missing" in rows, f"Esc did not return to rows: {rows}")
    overview = screen.send(b"\x1b", 0.5)
    require("Overview" in overview.splitlines()[0] and "RX" in overview,
            f"second Esc did not restore the overview: {overview}")


def run_report_view(bin_path: pathlib.Path, data: pathlib.Path, env: dict[str, str]) -> None:
    create_report_history(data)
    report_env = env.copy()
    report_env["HEATLOG_DATA_DIR"] = str(data)
    master, slave = pty.openpty()
    fcntl.ioctl(slave, termios.TIOCSWINSZ, struct.pack("HHHH", 24, 80, 0, 0))
    tty.setraw(slave)
    tui = subprocess.Popen([str(bin_path), "tui"], env=report_env, stdin=slave,
                           stdout=slave, stderr=subprocess.PIPE, close_fds=True)
    os.close(slave)
    screen = Screen(master)
    try:
        app_view = screen.read_for(0.7)
        require(tui.poll() is None, f"synthetic-history TUI exited at startup: {app_view}")
        require("Applications" in app_view, f"application view was not shown: {app_view}")
        app_heading = next((line for line in app_view.splitlines() if "CPU pp" in line), "")
        require(app_heading and app_heading.index("CPU pp") < app_heading.index("RAM") <
                app_heading.index("Application") < app_heading.index("Read") < app_heading.index("Write"),
                f"application disk columns are not ordered after CPU, RAM, and name: {app_heading}")
        zero_app = next((line for line in app_view.splitlines() if "app-zero" in line), "")
        missing_app = next((line for line in app_view.splitlines() if "app-missing" in line), "")
        require(zero_app and missing_app, f"synthetic app rows are not visible: {app_view}")
        require(zero_app.index("app-zero") < zero_app.index("0 B/s") and
                zero_app.count("0 B/s") >= 2,
                f"application disk rate should follow its name and render measured zero: {zero_app}")
        require(missing_app.index("app-missing") < missing_app.index("—") and
                missing_app.count("—") >= 2,
                f"application disk rate should follow its name and render unavailable as —: {missing_app}")

        check_navigation(screen)
        screen.send(b"/app-zero\r")
        pinned = screen.send(b"\r")
        require("P RAM 1.05 MB (0.10 %)" in pinned,
                f"pinned RAM should show RSS in MB and machine percentage: {pinned}")
        screen.send(b"u")

        process_view = screen.send(b"p")
        require("Processes" in process_view, f"p did not open process view: {process_view}")
        process_heading = next((line for line in process_view.splitlines() if "CPU pp" in line), "")
        require(process_heading and process_heading.index("CPU pp") < process_heading.index("RAM") <
                process_heading.index("Process") < process_heading.index("Read") < process_heading.index("Write"),
                f"process disk columns are not ordered after CPU, RAM, and name: {process_heading}")
        zero_process = next((line for line in process_view.splitlines() if "PID 101" in line), "")
        missing_process = next((line for line in process_view.splitlines() if "PID 102" in line), "")
        require(zero_process and missing_process, f"synthetic process rows are not visible: {process_view}")
        require(zero_process.index("PID 101") < zero_process.index("0 B/s") and
                zero_process.count("0 B/s") >= 2,
                f"process disk rate should follow its name and render measured zero: {zero_process}")
        require(missing_process.index("PID 102") < missing_process.index("—") and
                missing_process.count("—") >= 2,
                f"process disk rate should follow its name and render unavailable as —: {missing_process}")
        details = screen.send(b"\rjk\r")
        require("Selected process" in details and "PID 101" in details and "0 B/s" in details,
                f"process detail did not show its PID and measured zero: {details}")
        screen.send(b"\x1b", 0.5)
        screen.send(b"\x1b", 0.5)
        screen.send(b"q")
        try:
            tui.wait(timeout=3)
        except subprocess.TimeoutExpired:
            tui.kill()
            raise AssertionError("q did not close the synthetic-history TUI")
        require(tui.returncode == 0, f"synthetic-history TUI exited with status {tui.returncode}")
    finally:
        if tui.poll() is None:
            tui.kill()
            tui.wait()
        os.close(master)


def main() -> None:
    require(BIN.is_file(), f"binary not found: {BIN}")
    with tempfile.TemporaryDirectory(prefix="heatlog-tui-smoke-") as td:
        data = pathlib.Path(td)
        env = os.environ.copy()
        env["HEATLOG_DATA_DIR"] = str(data)
        collector = subprocess.Popen([str(BIN), "collect"], env=env,
                                     stdout=subprocess.DEVNULL, stderr=subprocess.PIPE)
        master, slave = pty.openpty()
        fcntl.ioctl(slave, termios.TIOCSWINSZ, struct.pack("HHHH", 24, 80, 0, 0))
        tty.setraw(slave)
        tui = None
        try:
            wait_until(lambda: frame_count(data) >= 2, 20,
                       "real collector did not record two intervals in the private data directory")
            initial_count = frame_count(data)
            tui = subprocess.Popen([str(BIN), "tui"], env=env, stdin=slave, stdout=slave,
                                   stderr=subprocess.PIPE, close_fds=True)
            os.close(slave)
            screen = Screen(master)
            view = screen.read_for(1)
            if tui.poll() is not None:
                error = tui.stderr.read().decode(errors="replace") if tui.stderr else ""
                raise AssertionError(f"TUI exited during startup ({tui.returncode}): {error}")
            require("Heatlog" in view, f"TUI did not draw its initial screen: {view}")
            require(status(view) == "PAUSED", f"TUI did not start paused: {view}")
            initial_through = shown_through(view)

            # The fresh collector keeps adding intervals while the TUI stays paused.
            wait_until(lambda: frame_count(data) > initial_count, 12,
                       "collector did not add a new interval while TUI was paused")
            paused = screen.send(b"p")
            require(status(paused) == "PAUSED", f"new TUI screen does not identify paused mode: {paused}")
            require(shown_through(paused) == initial_through,
                    f"paused history moved after a new collector sample: {initial_through} -> {shown_through(paused)}")
            require("RX" in paused and "TX" in paused,
                    f"compact receive/transmit charts are missing: {paused}")
            require("Read" in paused and "Write" in paused,
                    f"compact disk read/write charts are missing: {paused}")
            require("Temp" in paused,
                    f"temperature value or missing-sensor mark is absent: {paused}")

            # Space returns to the latest record and enables automatic live following.
            live = screen.send(b" ")
            require(status(live) == "LIVE", f"Space did not enable live mode: {live}")
            before_follow = shown_through(live)
            live_count = frame_count(data)
            wait_until(lambda: frame_count(data) > live_count, 12,
                       "collector did not add a new interval while live mode was enabled")
            live = screen.read_for(2)
            require(status(live) == "LIVE", f"live mode was not retained after a new interval: {live}")
            require(shown_through(live) != before_follow,
                    f"live view did not follow the newer interval ({before_follow}): {live}")

            paused_again = screen.send(b" ")
            require(status(paused_again) == "PAUSED", f"Space did not pause live mode: {paused_again}")
            screen.send(b" ")

            navigated = screen.send(b"h")
            require(status(navigated) == "PAUSED", f"time navigation did not pause live mode: {navigated}")

            jump = screen.send(b"g")
            require("Go to time" in jump, f"g did not open the time prompt: {jump}")
            jump = screen.send(b"\x1b", 0.5)
            search = screen.send(b"/")
            require("Find" in search, f"/ did not open the application search prompt: {search}")
            screen.send(b"\x1b", 0.5)

            screen.send(b"q")
            try:
                tui.wait(timeout=3)
            except subprocess.TimeoutExpired:
                tui.kill()
                raise AssertionError("q did not close the TUI")
            require(tui.returncode == 0, f"TUI exited with status {tui.returncode}")
            run_report_view(BIN, data / "synthetic-report", env)
        finally:
            if tui is not None and tui.poll() is None:
                tui.send_signal(signal.SIGTERM)
                try:
                    tui.wait(timeout=3)
                except subprocess.TimeoutExpired:
                    tui.kill()
                    tui.wait()
            os.close(master)
            if collector.poll() is None:
                collector.send_signal(signal.SIGTERM)
                try:
                    collector.wait(timeout=8)
                except subprocess.TimeoutExpired:
                    collector.kill()
                    collector.wait()
            if collector.returncode not in (0, -signal.SIGTERM):
                error = collector.stderr.read().decode(errors="replace") if collector.stderr else ""
                raise AssertionError(f"collector exited with status {collector.returncode}: {error}")

    print("TUI smoke check passed")


if __name__ == "__main__":
    main()

#!/usr/bin/env python3
"""Measure the installed/release collector in a fresh, private history directory."""
import argparse
import datetime
import json
import os
from pathlib import Path
import resource
import signal
import sqlite3
import statistics
import subprocess
import tempfile
import time

parser = argparse.ArgumentParser()
parser.add_argument("binary", type=Path)
parser.add_argument("--seconds", type=int, default=1800)
args = parser.parse_args()
if args.seconds < 10:
    parser.error("measurement requires at least two sample periods")

with tempfile.TemporaryDirectory(prefix="heatlog-measure-") as tmp:
    start_utc = datetime.datetime.now(datetime.timezone.utc)
    start = time.monotonic()
    proc = subprocess.Popen([args.binary.resolve(), "collect"],
                            env={**os.environ, "HEATLOG_DATA_DIR": tmp})
    try:
        # Start the timed window after SQLite has committed the initial baseline.
        # Allow the final scheduled transaction to commit before sending SIGTERM.
        for _ in range(100):
            if list(Path(tmp).glob("*.sqlite3")):
                break
            if proc.poll() is not None:
                raise RuntimeError("collector failed during initialization")
            time.sleep(0.05)
        else:
            raise RuntimeError("collector did not initialize its database")
        try:
            proc.wait(timeout=args.seconds + 0.25)
            raise RuntimeError(f"collector exited during measurement ({proc.returncode})")
        except subprocess.TimeoutExpired:
            pass
    finally:
        proc.send_signal(signal.SIGTERM)
        proc.wait(timeout=10)
    elapsed = time.monotonic() - start
    if proc.returncode:
        raise SystemExit(f"collector failed ({proc.returncode})")
    usage = resource.getrusage(resource.RUSAGE_CHILDREN)
    samples = []
    gaps = []
    size = 0
    for path in sorted(Path(tmp).glob("*.sqlite3")):
        size += sum(file.stat().st_size for file in path.parent.glob(path.name + "*"))
        with sqlite3.connect(f"{path.as_uri()}?mode=ro", uri=True) as db:
            samples.extend(db.execute("SELECT process_count,scan_us FROM frames WHERE reason IS NULL"))
            gaps.extend(row[0] for row in db.execute("SELECT reason FROM frames WHERE reason IS NOT NULL AND start_us<>end_us"))
    counts, scans = zip(*samples)
    print(json.dumps({
        "started_utc": start_utc.isoformat(), "elapsed_s": round(elapsed, 2),
        "samples": len(counts), "missed_intervals": max(0, args.seconds // 5 - len(counts)),
        "gaps": gaps, "visible_processes_min_mean_max": [min(counts), round(statistics.mean(counts), 1), max(counts)],
        "scan_ms_mean_max": [round(statistics.mean(scans) / 1000, 3), round(max(scans) / 1000, 3)],
        "cpu_pct_one_core": round((usage.ru_utime + usage.ru_stime) * 100 / elapsed, 4),
        "peak_rss_mib": round(usage.ru_maxrss / 1024, 3),
        "database_bytes": size, "projected_seven_days_mib": round(size * 604800 / elapsed / 1048576, 1)
    }, indent=2))

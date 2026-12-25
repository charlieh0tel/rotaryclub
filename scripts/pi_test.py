#!/usr/bin/env python3
"""Run the installed rotaryclub on live audio and collect how it does.

Records for a while, prints a short report, and packs the report, the
bearings, the log and the audio into one file to send back. Needs only
Python. The audio holds whatever the receiver heard.

    python3 pi_test.py --device plughw:CARD=Device,DEV=0 --seconds 60
"""

import argparse
import csv
import datetime
import itertools
import os
import platform
import re
import signal
import statistics
import subprocess
import sys
import tarfile
import threading
import time
from pathlib import Path


def output_of(command):
    try:
        result = subprocess.run(
            command, check=False, capture_output=True, text=True, timeout=20
        )
    except (OSError, subprocess.TimeoutExpired) as error:
        return f"{error}"
    return (result.stdout + result.stderr).strip()


def read(path):
    try:
        return Path(path).read_text().strip("\0\n ")
    except OSError:
        return "unknown"


def cpu_seconds(pid):
    """Processor time a process has used, or None once it has gone."""
    try:
        fields = Path(f"/proc/{pid}/stat").read_text().rpartition(")")[2].split()
    except OSError:
        return None
    return (int(fields[11]) + int(fields[12])) / os.sysconf("SC_CLK_TCK")


def percentile(values, fraction):
    return sorted(values)[min(int(len(values) * fraction), len(values) - 1)]


def summarize(rows, delays, log, cpu, seconds):
    lost = [int(n) for n in re.findall(r"capture lost (\d+) frame", log)]
    lines = [
        f"CPU: {100 * cpu / seconds:.0f}% of one core",
        f"Lost audio: {len(lost)} times, {sum(lost)} frames",
        f"North warnings: {log.lower().count('no north')}",
        f"Bearings: {len(rows)} in {seconds:.0f} s",
    ]
    if not rows:
        return lines
    times = [datetime.datetime.fromisoformat(row["ts"]) for row in rows]
    steps = [(b - a).total_seconds() for a, b in itertools.pairwise(times)]
    present = [row for row in rows if row["signal_present"] == "true"]
    lines += [
        f"Median delay from capture to output: {1000 * statistics.median(delays):.0f} ms",
        f"Worst delay from capture to output: {1000 * max(delays):.0f} ms",
        f"Times that went backwards: {sum(step < 0 for step in steps)}",
        f"Longest wait between bearings: {max(steps, default=0):.2f} s",
        f"Signal present: {100 * len(present) / len(rows):.0f}% of bearings",
    ]
    for column, unit in (("snr_db", "dB"), ("bearing_uncertainty_deg", "deg")):
        values = [float(row[column]) for row in present if row[column]]
        if values:
            lines.append(
                f"{column} with a signal: median {statistics.median(values):.1f} {unit}, "
                f"middle 80% {percentile(values, 0.1):.1f} to {percentile(values, 0.9):.1f}"
            )
    return lines


def main():
    parser = argparse.ArgumentParser(description=__doc__.split("\n")[0])
    parser.add_argument("--device", help="a name from rotaryclub --list-devices")
    parser.add_argument("--seconds", type=float, default=60.0)
    parser.add_argument("--program", default="rotaryclub")
    parser.add_argument("--no-audio", action="store_true", help="do not keep the audio")
    parser.add_argument(
        "extra", nargs="*", help="options for rotaryclub, after a -- of their own"
    )
    args = parser.parse_args()

    started = datetime.datetime.now().strftime("%Y%m%d-%H%M%S")
    folder = Path(f"rotaryclub-test-{started}")
    folder.mkdir()
    command = [args.program, "--format", "csv", "-v"]
    if args.device:
        command += ["--device", args.device]
    if not args.no_audio:
        command += ["--dump-audio", str(folder / "audio.wav")]
    command += args.extra

    print(f"Listening for {args.seconds:.0f} s. Transmit part of the time.")
    lines, arrivals = [], []
    with open(folder / "log.txt", "w") as log:
        try:
            process = subprocess.Popen(
                command, stdout=subprocess.PIPE, stderr=log, text=True
            )
        except OSError as error:
            sys.exit(f"cannot run {args.program}: {error}")

        def collect():
            for line in process.stdout:
                arrivals.append(time.time())
                lines.append(line)

        reader = threading.Thread(target=collect)
        reader.start()
        begin = time.monotonic()
        cpu = 0.0
        while time.monotonic() - begin < args.seconds and process.poll() is None:
            time.sleep(0.2)
            cpu = cpu_seconds(process.pid) or cpu
        seconds = time.monotonic() - begin
        died = process.poll() is not None
        if not died:
            process.send_signal(signal.SIGINT)
        try:
            process.wait(timeout=15)
        except subprocess.TimeoutExpired:
            process.kill()
            process.wait()
        reader.join()

    (folder / "bearings.csv").write_text("".join(lines))
    log_text = (folder / "log.txt").read_text()
    rows = list(csv.DictReader(lines))
    delays = [
        arrived - datetime.datetime.fromisoformat(row["ts"]).timestamp()
        for arrived, row in zip(arrivals[1:], rows)
    ]
    report = [
        f"Machine: {read('/proc/device-tree/model')}",
        f"Processor: {platform.machine()}, {os.cpu_count()} cores",
        f"System: {platform.platform()}",
        f"Package: {output_of(['dpkg-query', '-W', 'rotaryclub'])}",
        f"Command: {' '.join(command)}",
        f"Throttled: {output_of(['vcgencmd', 'get_throttled'])}",
        "",
        *summarize(rows, delays, log_text, cpu, seconds),
    ]
    if died:
        report += ["", f"STOPPED EARLY with exit code {process.returncode}:"]
        report += log_text.splitlines()[-5:]
    report += ["", "Devices:", output_of([args.program, "--list-devices"])]
    (folder / "report.txt").write_text("\n".join(report) + "\n")

    archive = f"{folder}.tar.gz"
    with tarfile.open(archive, "w:gz") as tar:
        tar.add(folder)
    print("\n".join(report[: report.index("Devices:") - 1]))
    print(f"\nPlease send back {archive}")


if __name__ == "__main__":
    main()

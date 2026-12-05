#!/usr/bin/env python3
"""
codebase_watchdog.py — defensive agentic script watcher.

Watches a codebase (or any download directory, e.g. a torrent staging area)
and flags "poisoning" attempts: suspicious file changes, new executables,
dependency-manifest tampering, and known-bad code patterns.

Usage:
    python3 codebase_watchdog.py /path/to/watch [--baseline] [--quarantine]

Modes:
    (default)   Watch mode: monitor continuously, alert + optionally quarantine.
    --baseline  Snapshot mode: record file hashes, exit. Run this BEFORE you
                trust the tree (e.g. right after verifying SHA256SUMS).

Exit codes: 0 clean / 1 alerts raised. Alerts also go to stdout and
<watch_dir>/.watchdog_alerts.log.
"""

import argparse
import hashlib
import json
import os
import re
import shutil
import sys
import time
from datetime import datetime

# Patterns that suggest a poisoned/malicious script
SUSPICIOUS_PATTERNS = [
    (r"eval\s*\(\s*(base64|codecs|zlib|marshal|__import__)", "dynamic eval of decoded payload"),
    (r"exec\s*\(\s*(base64|codecs|zlib|marshal)", "exec of decoded payload"),
    (r"subprocess\..*(curl|wget).*(\|\s*(sh|bash)|-O\s*-)", "download-and-pipe-to-shell"),
    (r"os\.system\s*\(.*(curl|wget)", "shell download execution"),
    (r"__import__\(['\"](socket|subprocess|ctypes)['\"]\).*base64", "hidden import of dangerous module"),
    (r"(rm\s+-rf\s+(/|~|\$HOME))", "destructive deletion command"),
    (r"(crontab|systemd|launchd|\.bashrc|\.profile|authorized_keys)", "persistence mechanism touched"),
    (r"(urllib|requests)\.urlopen.*(exec|eval|subprocess)", "remote code fetch-and-run"),
    (r"Set-ExecutionPolicy|IEX\s*\(|Invoke-Expression.*(Net\.WebClient|DownloadString)", "PowerShell download-cradle"),
]
COMPILED = [(re.compile(p, re.I), why) for p, why in SUSPICIOUS_PATTERNS]

DEPENDENCY_FILES = {"package.json", "requirements.txt", "pyproject.toml",
                    "Cargo.toml", "go.mod", "Gemfile", "package-lock.json",
                    "poetry.lock", "yarn.lock", "composer.json"}

SCAN_EXTS = {".py", ".js", ".ts", ".sh", ".bash", ".pl", ".rb", ".php",
             ".ps1", ".bat", ".cmd", ".mjs", ".cjs", ".json", ".toml", ".txt"}


def sha256(path):
    h = hashlib.sha256()
    with open(path, "rb") as f:
        for chunk in iter(lambda: f.read(1 << 20), b""):
            h.update(chunk)
    return h.hexdigest()


def is_executable(path):
    return os.access(path, os.X_OK) and not os.path.isdir(path)


def scan_content(path):
    """Yield (severity, why) hits for a file's content."""
    try:
        with open(path, "rb") as f:
            raw = f.read(2 << 20)  # cap at 2 MB
        if b"\x00" in raw[:4096]:
            return  # binary file, skip
        text = raw.decode("utf-8", "ignore")
    except OSError:
        return
    for rx, why in COMPILED:
        if rx.search(text):
            yield ("HIGH", why)


class Watchdog:
    def __init__(self, root, quarantine=False):
        self.root = os.path.abspath(root)
        self.quarantine = quarantine
        self.quarantined = set()  # rel paths already moved this pass
        self.baseline_path = os.path.join(self.root, ".watchdog_baseline.json")
        self.alert_path = os.path.join(self.root, ".watchdog_alerts.log")
        self.quar_dir = os.path.join(self.root, ".quarantine")

    # ---------- baseline ----------
    def snapshot(self):
        snap = {}
        for dirpath, dirnames, filenames in os.walk(self.root):
            dirnames[:] = [d for d in dirnames if d not in {".quarantine", ".git", "node_modules", "__pycache__"}]
            for name in filenames:
                if name in {".watchdog_baseline.json", ".watchdog_alerts.log"}:
                    continue
                p = os.path.join(dirpath, name)
                rel = os.path.relpath(p, self.root)
                try:
                    snap[rel] = {"sha256": sha256(p), "size": os.path.getsize(p),
                                 "exec": is_executable(p)}
                except OSError:
                    pass
        with open(self.baseline_path, "w") as f:
            json.dump({"created": datetime.now().isoformat(), "files": snap}, f, indent=1)
        print(f"[baseline] recorded {len(snap)} files -> {self.baseline_path}")
        return snap

    def load_baseline(self):
        if not os.path.exists(self.baseline_path):
            print(f"[watchdog] NO BASELINE at {self.baseline_path}\n"
                  f"           Run with --baseline on a KNOWN-GOOD tree first.", file=sys.stderr)
            return {}
        with open(self.baseline_path) as f:
            return json.load(f)["files"]

    # ---------- alerting ----------
    def alert(self, severity, rel, why):
        line = f"[{datetime.now():%Y-%m-%d %H:%M:%S}] {severity:<4} {rel} :: {why}"
        print(line)
        with open(self.alert_path, "a") as f:
            f.write(line + "\n")
        if self.quarantine and severity in {"HIGH", "CRIT"} and rel not in self.quarantined:
            self.quarantine_file(rel)

    def quarantine_file(self, rel):
        src = os.path.join(self.root, rel)
        dst = os.path.join(self.quar_dir, rel.replace(os.sep, "__"))
        self.quarantined.add(rel)
        os.makedirs(self.quar_dir, exist_ok=True)
        try:
            shutil.move(src, dst)
            os.chmod(dst, 0o400)  # read-only, no exec
            print(f"           -> quarantined to {dst}")
        except OSError as e:
            print(f"           -> quarantine FAILED: {e}")

    # ---------- diff + scan ----------
    def check(self):
        baseline = self.load_baseline()
        alerts = 0
        seen = set()
        for dirpath, dirnames, filenames in os.walk(self.root):
            dirnames[:] = [d for d in dirnames if d not in {".quarantine", ".git", "node_modules", "__pycache__"}]
            for name in filenames:
                if name in {".watchdog_baseline.json", ".watchdog_alerts.log"}:
                    continue
                p = os.path.join(dirpath, name)
                rel = os.path.relpath(p, self.root)
                seen.add(rel)
                ext = os.path.splitext(name)[1].lower()
                b = baseline.get(rel)

                if b is None:
                    self.alert("CRIT", rel, "NEW FILE not in baseline")
                    alerts += 1
                    if ext in SCAN_EXTS or is_executable(p):
                        for sev, why in scan_content(p) or []:
                            self.alert(sev, rel, why)
                            alerts += 1
                else:
                    try:
                        h = sha256(p)
                    except OSError:
                        continue
                    if h != b["sha256"]:
                        self.alert("HIGH", rel, f"MODIFIED (baseline {b['sha256'][:12]}.. -> {h[:12]}..)")
                        alerts += 1
                    if is_executable(p) and not b.get("exec"):
                        self.alert("MED", rel, "execute bit ADDED to previously non-exec file")
                        alerts += 1
                    if name in DEPENDENCY_FILES and h != b["sha256"]:
                        self.alert("CRIT", rel, "DEPENDENCY MANIFEST TAMPERED")
                        alerts += 1
                    if ext in SCAN_EXTS and h != b["sha256"]:
                        for sev, why in scan_content(p) or []:
                            self.alert(sev, rel, why)
                            alerts += 1

        for rel in baseline:
            if rel not in seen:
                self.alert("MED", rel, "FILE DELETED since baseline")
                alerts += 1
        return alerts

    # ---------- continuous watch ----------
    def watch(self, interval=5.0):
        print(f"[watchdog] watching {self.root} every {interval}s (Ctrl+C to stop)")
        try:
            while True:
                n = self.check()
                if n:
                    print(f"[!] {n} alert(s) — see {self.alert_path}")
                time.sleep(interval)
        except KeyboardInterrupt:
            print("\n[watchdog] stopped")


def main():
    ap = argparse.ArgumentParser(description="Defensive agentic script watcher")
    ap.add_argument("watch_dir")
    ap.add_argument("--baseline", action="store_true", help="record known-good snapshot and exit")
    ap.add_argument("--quarantine", action="store_true", help="auto-quarantine HIGH/CRIT findings")
    ap.add_argument("--interval", type=float, default=5.0)
    a = ap.parse_args()
    if not os.path.isdir(a.watch_dir):
        sys.exit(f"not a directory: {a.watch_dir}")
    wd = Watchdog(a.watch_dir, quarantine=a.quarantine)
    if a.baseline:
        wd.snapshot()
        sys.exit(0)
    sys.exit(1 if wd.check() else 0) if not sys.stdin.isatty() else wd.watch(a.interval)


if __name__ == "__main__":
    main()

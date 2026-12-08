#!/usr/bin/env python3
"""Line budget for tracked source files (ADR 0041).

Usage: file_lines.py            check; exit 1 with one line per problem
       file_lines.py --ratchet  lower baseline entries to the current counts, drop fixed ones
       file_lines.py --selftest
"""
import os
import subprocess
import sys
from pathlib import Path

LIMIT = 1000
EXTENSIONS = {".rs", ".ts", ".tsx", ".mts", ".js", ".jsx", ".mjs", ".cjs", ".py", ".sh", ".css"}
BASELINE = Path("checks/baseline/file-lines.txt")
SPLIT_HINT = "split it (AGENTS.md, 'File size'); never raise the baseline"


def parse_baseline(text):
    entries = {}
    for line in text.splitlines():
        if line.strip() and not line.startswith("#"):
            count, path = line.split(maxsplit=1)
            entries[path] = int(count)
    return entries


def problems(counts, baseline, base_baseline):
    """counts: path -> lines now; baseline: path -> allowed; base_baseline: baseline at the base ref, None before it existed.

    A split may move lines to new baselined paths (flow.rs -> flow/tests.rs) as long as no path
    is raised and the baseline total does not grow."""
    out = []
    for path, lines in sorted(counts.items()):
        allowed = baseline.get(path, LIMIT)
        if lines > allowed:
            out.append(f"{path}: {lines} lines, budget {allowed}: {SPLIT_HINT}")
    for path, allowed in sorted(baseline.items()):
        lines = counts.get(path, 0)
        if lines < allowed:
            out.append(f"{path}: baseline says {allowed}, file has {lines}: run scripts/file_lines.py --ratchet")
    if base_baseline is not None:
        for path, allowed in sorted(baseline.items()):
            if path in base_baseline and allowed > base_baseline[path]:
                out.append(f"{BASELINE}: {path} raised over the base: {SPLIT_HINT}")
        if sum(baseline.values()) > sum(base_baseline.values()):
            out.append(f"{BASELINE}: total grew over the base: {SPLIT_HINT}")
    return out


def ratchet(counts, baseline):
    return {p: min(n, counts[p]) for p, n in baseline.items() if counts.get(p, 0) > LIMIT}


def render(baseline):
    lines = [f"{n} {p}" for p, n in sorted(baseline.items(), key=lambda e: (-e[1], e[0]))]
    return "# ADR 0041: over-budget files; entries may only go down (scripts/file_lines.py --ratchet)\n" + "\n".join(lines) + "\n"


def tracked_counts():
    files = subprocess.run(["git", "ls-files", "-z"], capture_output=True, check=True).stdout.decode().split("\0")
    counts = {}
    for f in files:
        p = Path(f)
        if p.suffix in EXTENSIONS and p.is_file():
            data = p.read_bytes()
            counts[f] = data.count(b"\n") + (1 if data and not data.endswith(b"\n") else 0)
    return counts


def base_baseline():
    """Baseline at FILE_LINES_BASE (CI sets it; default origin/main). A missing ref fails, never skips."""
    ref = os.environ.get("FILE_LINES_BASE", "origin/main")
    if subprocess.run(["git", "rev-parse", "--verify", "-q", f"{ref}^{{commit}}"], capture_output=True).returncode:
        sys.exit(f"file_lines: base ref {ref} not found; fetch it or set FILE_LINES_BASE")
    shown = subprocess.run(["git", "show", f"{ref}:{BASELINE}"], capture_output=True)
    return parse_baseline(shown.stdout.decode()) if shown.returncode == 0 else None


def selftest():
    over = LIMIT + 10
    assert problems({"a.rs": over}, {}, None), "new file over budget fails"
    assert problems({"a.rs": over + 1}, {"a.rs": over}, None), "baselined file growing fails"
    assert problems({"a.rs": over - 1}, {"a.rs": over}, None), "stale entry fails"
    assert problems({}, {"a.rs": over}, None), "entry for a deleted file fails"
    assert not problems({"a.rs": over, "b.rs": 5}, {"a.rs": over}, {"a.rs": over}), "at entry passes"
    assert problems({"a.rs": over}, {"a.rs": over}, {}), "baseline gaining a path fails"
    assert problems({"a.rs": over}, {"a.rs": over}, {"a.rs": over - 1}), "baseline raised fails"
    split = {"f/mod.rs": over, "f/tests.rs": over}
    assert not problems(split, split, {"f.rs": 2 * over}), "split into baselined parts passes"
    assert problems(split, split, {"f.rs": 2 * over - 1}), "split that adds lines fails"
    assert ratchet({"a.rs": over - 5, "b.rs": 3}, {"a.rs": over, "b.rs": over}) == {"a.rs": over - 5}
    assert parse_baseline(render({"a.rs": over})) == {"a.rs": over}
    print("file_lines selftest ok")


def main():
    top = subprocess.run(["git", "rev-parse", "--show-toplevel"], capture_output=True, check=True)
    os.chdir(top.stdout.decode().strip())
    if "--selftest" in sys.argv:
        return selftest()
    counts = tracked_counts()
    baseline = parse_baseline(BASELINE.read_text()) if BASELINE.exists() else {}
    if "--ratchet" in sys.argv:
        BASELINE.write_text(render(ratchet(counts, baseline)))
        return
    found = problems(counts, baseline, base_baseline())
    for p in found:
        print(p, file=sys.stderr)
    sys.exit(1 if found else 0)


if __name__ == "__main__":
    main()

#!/usr/bin/env python3
"""Shift `](../../path#LN)` line refs in docs/reference pages from commit OLD to the working tree.

usage: remap-lines.py OLD docs/reference/*.md
Unchanged lines move by the diff offset. Lines inside a changed hunk get a best guess (same offset into the new hunk)
and are printed as `page: path#LN changed` so a human (or agent) re-checks them.
"""
import re, subprocess, sys

old, pages = sys.argv[1], sys.argv[2:]
LINK = re.compile(r'(\]\(\.\./\.\./)([^)#]+)#L(\d+)(\))')
HUNK = re.compile(r'^@@ -(\d+)(?:,(\d+))? \+(\d+)(?:,(\d+))? @@', re.M)
cache = {}


def hunks(path):
    if path not in cache:
        out = subprocess.run(['git', 'diff', '-U0', old, '--', path], capture_output=True, text=True).stdout
        cache[path] = [(int(a), int(b or 1), int(c), int(d or 1)) for a, b, c, d in HUNK.findall(out)]
    return cache[path]


def remap(path, n):
    shift = 0
    for a, b, c, d in hunks(path):
        # pure insertion (b == 0) sits after old line a; a change covers old a..a+b-1
        if b == 0:
            if n > a:
                shift += d
            continue
        if n < a:
            break
        if n < a + b:
            return -(c + min(n - a, max(d - 1, 0)))  # best guess, flagged
        shift += d - b
    return n + shift


for page in pages:
    text = open(page).read()
    flagged = []

    def sub(m):
        new = remap(m.group(2), int(m.group(3)))
        if new < 0:
            new = -new
            flagged.append(f'{m.group(2)}#L{new}')
        return f'{m.group(1)}{m.group(2)}#L{new}{m.group(4)}'

    text = LINK.sub(sub, text)
    # keep link text `file:N`, `:N` and ranges `:N-M` in step with the anchor
    def text_fix(m):
        pre, n, hi, tick, target, anchor = m.groups()
        rng = f'-{int(hi[1:]) + int(anchor) - int(n)}' if hi else ''
        return f'[{pre}:{anchor}{rng}{tick}]({target})'
    text = re.sub(r'\[(`?[^\]`]*?):(\d+)(-\d+)?(`?)\]\((\.\./\.\./[^)#]+#L(\d+))\)', text_fix, text)
    open(page, 'w').write(text)
    for f in sorted(set(flagged)):
        print(f'{page}: {f} changed')

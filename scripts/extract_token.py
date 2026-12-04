"""Print the last OAuth token found in a recorded `claude setup-token` session."""
import re
import sys

raw = open(sys.argv[1], encoding="utf-8", errors="replace").read()
text = re.sub(r"\x1b\[[0-9;?]*[ -/]*[@-~]|\x1b\][^\x07\x1b]*(\x07|\x1b\\)", "", raw)
lines = re.split(r"\r\n|\r|\n", text)

found = None
for i, line in enumerate(lines):
    m = re.search(r"sk-ant-oat[0-9A-Za-z_-]+$", line.rstrip())
    if not m:
        continue
    token = m.group(0)
    # The TUI hard-wraps the token at terminal width; rejoin continuation lines.
    for nxt in lines[i + 1:]:
        part = nxt.strip()
        if not re.fullmatch(r"[0-9A-Za-z_-]+", part):
            break
        token += part
    found = token
if not found:
    sys.exit(1)
print(found)

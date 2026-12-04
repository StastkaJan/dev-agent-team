"""Summarize a stream-json run: per-window quota utilization and the result."""
import json
import sys
import time

for line in sys.stdin:
    try:
        o = json.loads(line)
    except ValueError:
        continue
    if o.get("type") == "rate_limit_event":
        info = o["rate_limit_info"]
        for name, w in (info.get("unifiedWindows") or {}).items():
            reset = time.strftime("%a %H:%M", time.localtime(w["resetsAt"]))
            print(f"{name}: {w['utilization']:.0%} used, resets {reset}")
        print("status:", info["status"])
    elif o.get("type") == "assistant" and o.get("is_api_error_message"):
        print("error:", o.get("error"))
    elif o.get("type") == "result":
        print("result:", "error" if o.get("is_error") else "ok", "-", o.get("result"))

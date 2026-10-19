"""Follow dat events: scripts/watch_events.py [data/state.db] [--all].

Prints state changes, gates, finished jobs, inbox items and PRs once each.
Exits when `dat serve` is no longer running.
"""
import json
import sqlite3
import subprocess
import sys
import time

args = [a for a in sys.argv[1:] if a != "--all"]
db = args[0] if args else "data/state.db"
# New events only, unless --all replays the history.
last = 0 if "--all" in sys.argv else (sqlite3.connect(db).execute("select max(seq) from events").fetchone()[0] or 0)
while True:
    try:
        rows = sqlite3.connect(db).execute(
            "select seq, team_id, kind, json from events where seq > ? order by seq", (last,)
        ).fetchall()
    except sqlite3.Error:
        rows = []
    for seq, team, kind, raw in rows:
        last = seq
        d = json.loads(raw)
        if kind == "state":
            print(f"{team} STATE {d['from']} -> {d['to']} {(d.get('note') or '')[:400]}", flush=True)
        elif kind == "gate":
            print(f"{team} GATE {d['name']} ok={d['ok']}", flush=True)
        elif kind == "job_finished":
            out = d.get("output") or {}
            print(
                f"{team} JOB {d.get('role')} err={d.get('error')} cost={d.get('cost_usd') or 0:.4f} "
                f"status={out.get('status')} {str(out.get('summary', ''))[:160]}",
                flush=True,
            )
        elif kind in ("inbox", "pr"):
            print(f"{team} {kind.upper()} {json.dumps(d)[:250]}", flush=True)
    if subprocess.run(["pgrep", "-f", "dat serve"], capture_output=True).returncode != 0:
        print("SERVE EXITED", flush=True)
        sys.exit(0)
    time.sleep(3)

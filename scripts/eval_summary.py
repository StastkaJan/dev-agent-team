#!/usr/bin/env python3
"""Read-only summary of dat runs over a window (roadmap E1, ADR 0027/0029/0032).

    scripts/eval_summary.py [--db data/state.db] FROM TO      # dates YYYY-MM-DD, TO inclusive
    scripts/eval_summary.py --selftest

Definitions (the roadmap's, written down here):
- run: an `issues` row created in the window. Track: `review` when `ctx.review` is set, else `issue`.
- escalation: a `state` event to ESCALATED, plus an `escalation` card opened while the run was
  already ESCALATED (re-escalating writes no `state` event). A card belongs to a transition when
  the transition follows it within CARD_SLACK seconds (the card is written just before the state).
- cause: the first rule in CAUSES whose regex matches the card's `reason`; no card = "no card".
- cost: `cost_usd` of `job_finished` events, by the run's state at the job's start and by role.
"""
import argparse, datetime as dt, json, os, re, sqlite3, statistics, subprocess, sys
from collections import Counter, defaultdict

CARD_SLACK = 5
# 7a65a17 (30-minute offline retry) landed 2026-11-10; connection escalations are split at it.
OFFLINE_RETRY_TS = int(dt.datetime(2026, 11, 10, tzinfo=dt.timezone.utc).timestamp())

# (cause, regex) — first match wins; order matters.
CAUSES = [
    ("connection/auth", r"^(?!\w+ (blocked|failed)).*(\b(401|403)\b|unauthori[sz]ed|log in again)"),
    ("connection/cli", r"^(bkt|acli|glab) .*(dial tcp|lookup|connection|timeout|EOF)"),
    ("connection/transport", r"dial tcp|dns error|ECONNRESET|error sending request|connection reset|connection error"
                             r"|timed out|tcp connect error|SendRequest|network is unreachable"),
    ("ran out of turns", r"ran out of turns"),
    ("wrong or missing repo", r"no repo chosen|wrong repo|isn'?t in (the checked-out repo|/work)|not in /work"
                              r"|/work is (the )?wrong|code (this|the) (task|ticket) (depends on|needs).*(isn'?t|aren'?t)"),
    ("package or config", r"^package \S+:|workspace path|need a Claude model|unknown field|profile"),
    ("red check", r"tests? (still )?(pass|fail)|lint still failing|typecheck|gate failure|CI failure|disputing the tests"),
    ("setup or push", r"setup failed|docker pull|git (push|fetch)|husky"),
    ("agent gave up", r"\b(blocked|failed \(timed_out)|attempt limit|re-entered \d+ times"),
]
ROLE_RE = re.compile(r"^(\w+) (ran out of turns|blocked|failed)")


def cause(reason):
    if reason is None:
        return "no card", None
    for name, rx in CAUSES:
        if re.search(rx, reason, re.I | re.S):
            return name, rx
    return "other", None


def day(s):
    return int(dt.datetime.strptime(s, "%Y-%m-%d").replace(tzinfo=dt.timezone.utc).timestamp())


def summarize(c, start, end):
    runs = {}
    for key, created, ctx, size in c.execute(
            "SELECT key, created_at, ctx, size FROM issues WHERE created_at >= ? AND created_at < ?", (start, end)):
        ctx = json.loads(ctx or "{}")
        runs[key] = {"track": "review" if ctx.get("review") is not None else "issue", "size": size or "-",
                     "states": [], "cards": [], "jobs": []}
    if not runs:
        return {"runs": 0}
    q = ",".join("?" * len(runs))
    keys = list(runs)
    for key, ts, j in c.execute(f"SELECT team_id, ts, json FROM events WHERE kind='state' AND team_id IN ({q}) ORDER BY seq", keys):
        e = json.loads(j)
        runs[key]["states"].append((ts, e.get("from"), e.get("to")))
    for key, ts, b in c.execute(f"SELECT team_id, created_at, body_json FROM inbox WHERE kind='escalation' AND team_id IN ({q})", keys):
        runs[key]["cards"].append((ts, json.loads(b or "{}").get("reason", "")))
    for key, ts, j in c.execute(f"SELECT team_id, ts, json FROM events WHERE kind='job_finished' AND team_id IN ({q})", keys):
        e = json.loads(j)
        runs[key]["jobs"].append((ts, e.get("role") or "?", e.get("cost_usd") or 0.0, e.get("models") or [],
                                  e.get("turns"), e.get("max_turns"), e.get("out_of_turns")))

    out = {"runs": len(runs), "tracks": {}, "causes": Counter(), "cause_rules": Counter(), "conn_split": Counter(),
           "turns": Counter(), "cost_state": defaultdict(float), "cost_role": defaultdict(float), "sizes": Counter(),
           "turns_used": defaultdict(list)}
    per_track = defaultdict(lambda: {"runs": 0, "clean": 0, "escalations": 0, "costs": []})
    for key, r in runs.items():
        t = per_track[r["track"]]
        t["runs"] += 1
        out["sizes"][(r["track"], r["size"])] += 1
        esc = [ts for ts, _, to in r["states"] if to == "ESCALATED"]
        matched, events = set(), []
        for ts in esc:
            card = next((i for i, (cts, _) in enumerate(r["cards"]) if i not in matched and 0 <= ts - cts <= CARD_SLACK), None)
            if card is not None:
                matched.add(card)
            events.append((ts, r["cards"][card][1] if card is not None else None))
        events += [(cts, reason) for i, (cts, reason) in enumerate(r["cards"]) if i not in matched]
        t["escalations"] += len(events)
        t["clean"] += not events
        for ts, reason in events:
            name, rx = cause(reason)
            out["causes"][(r["track"], name)] += 1
            out["cause_rules"][(name, rx)] += 1
            if name.startswith("connection"):
                out["conn_split"][(name, "before" if ts < OFFLINE_RETRY_TS else "after")] += 1
            if name == "ran out of turns":
                m = ROLE_RE.match(reason or "")
                role = m.group(1) if m else "?"
                last = max((j for j in r["jobs"] if j[1] == role and j[0] <= ts + CARD_SLACK), default=None)
                out["turns"][(role, ",".join(last[3]) if last else "?")] += 1
        states = sorted(r["states"])
        for ts, role, cost, _, turns, cap, hit in r["jobs"]:
            if turns:
                out["turns_used"][role].append((turns, cap, bool(hit)))
            st = next((to for sts, _, to in reversed(states) if sts <= ts), "DETECTED")
            out["cost_state"][st] += cost
            out["cost_role"][role] += cost
        t["costs"].append(sum(j[2] for j in r["jobs"]))
    out["tracks"] = dict(per_track)
    out["checks_with_changes"] = c.execute(
        f"SELECT COUNT(*) FROM inbox WHERE team_id IN ({q}) AND kind IN ('plan_review','local_review','pr_ready') "
        "AND answer_json IS NOT NULL AND answer_json NOT LIKE '%approve%'", keys).fetchone()[0]
    out["escapes"] = escapes(c, keys)
    return out


ESCAPE_DAYS = 14


def git(repo, *args):
    r = subprocess.run(["git", "-C", repo, *args], capture_output=True, text=True)
    return r.stdout.strip() if r.returncode == 0 else None


def shortstat(text):
    """`git diff --shortstat` -> (files, added + deleted lines)."""
    nums = {k: int(n) for n, k in re.findall(r"(\d+) (file|insertion|deletion)", text or "")}
    return nums.get("file", 0), nums.get("insertion", 0) + nums.get("deletion", 0)


def escape_rules(repo, first, head, base_tip, since, title, branch):
    """ADR 0032's escape signals for one merged PR, from its checkout. File-level and
    message-based: a signal to read, not a gate."""
    pr_files = set((git(repo, "diff", "--name-only", f"{first}^", head) or "").splitlines())
    base = git(repo, "merge-base", base_tip, head) or f"{first}^"
    files, lines = shortstat(git(repo, "diff", "--shortstat", base, head))
    _, rework = shortstat(git(repo, "diff", "--shortstat", first, head))
    # Commits after the merge on the base side: not the PR's own (`^head`).
    log = git(repo, "log", "--branches", "--remotes", "--ancestry-path", f"{base_tip}..", f"^{head}",
              f"--since=@{since}", f"--until=@{since + ESCAPE_DAYS * 86400}", "--format=%H%x00%s%x00%B%x01") or ""
    revert = fix = 0
    for entry in filter(None, (e.strip() for e in log.split("\x01"))):
        sha, subject, body = (entry.split("\x00") + ["", ""])[:3]
        text = f"{subject}\n{body}".lower()
        if "revert" in text and any(t and t.lower() in text for t in (title, branch)):
            revert += 1
        elif re.search(r"\b(fix|bug|hotfix)", subject, re.I):
            touched = set((git(repo, "show", "--name-only", "--format=", sha) or "").splitlines())
            fix += bool(touched & pr_files)
    return {"files": files, "lines": lines, "rework": rework, "revert": revert, "follow_up_fix": fix}


def escapes(c, keys):
    """Per merged run with ADR 0032's events: the escape signals, or why it was skipped."""
    q = ",".join("?" * len(keys))
    rows = c.execute(f"SELECT team_id, ts, kind, json FROM events WHERE kind IN ('pushed','merged') AND team_id IN ({q}) ORDER BY seq", keys).fetchall()
    first, out = {}, []
    for key, ts, kind, j in rows:
        e = json.loads(j)
        if kind == "pushed":
            first.setdefault((key, e.get("repo")), e.get("sha"))
            continue
        ctx = json.loads(c.execute("SELECT ctx FROM issues WHERE key=?", (key,)).fetchone()[0] or "{}")
        repo = ctx.get("source") or os.path.join("data/repos", f"{e.get('repo')}.git")
        start, head, tip = first.get((key, e.get("repo"))), e.get("head_sha"), e.get("base_tip")
        row = {"run": key, "repo": e.get("repo"), "type": (ctx.get("issue") or {}).get("issue_type") or "-"}
        if not (start and head and tip and os.path.isdir(repo)):
            out.append({**row, "skipped": "no checkout or no pushed/merged shas"})
            continue
        out.append({**row, **escape_rules(repo, start, head, tip, ts, ctx.get("pr_title") or "", ctx.get("branch") or "")})
    return out


def report(o, start, end):
    p = print
    p(f"# Runs created {start} .. {end}: {o['runs']}")
    if not o["runs"]:
        return
    p("\n| Track | Runs | Without escalation | Escalations | Cost median / total |\n|---|---|---|---|---|")
    for name, t in sorted(o["tracks"].items()):
        p(f"| {name} | {t['runs']} | {t['clean']} | {t['escalations']} | ${statistics.median(t['costs']):.2f} / ${sum(t['costs']):.0f} |")
    p(f"\nChecks answered with changes: {o['checks_with_changes']}")
    p("\n## Escalations by cause\n| Cause | issue | review |\n|---|---|---|")
    for name in [n for n, _ in CAUSES] + ["other", "no card"]:
        i, r = o["causes"][("issue", name)], o["causes"][("review", name)]
        if i or r:
            p(f"| {name} | {i} | {r} |")
    p("\n## Connection escalations before / after 7a65a17 (2026-11-10)")
    for (name, when), n in sorted(o["conn_split"].items()):
        p(f"- {name} {when}: {n}")
    p("\n## Ran out of turns (role, model of its last job)")
    for (role, model), n in sorted(o["turns"].items()):
        p(f"- {role} {model}: {n}")
    p("\n## Turns used vs max_turns per role (jobs that report turns)")
    if not o["turns_used"]:
        p("no job_finished with turns yet")
    for role, js in sorted(o["turns_used"].items()):
        t = [x[0] for x in js]
        p(f"- {role}: {len(js)} jobs, median {statistics.median(t):g}, max {max(t)} of {max(x[1] or 0 for x in js)}; "
          f"hit the cap {sum(x[2] for x in js)}")
    p("\n## Cost by state\n" + "\n".join(f"- {s}: ${v:.2f}" for s, v in sorted(o["cost_state"].items(), key=lambda x: -x[1])))
    p("\n## Cost by role\n" + "\n".join(f"- {s}: ${v:.2f}" for s, v in sorted(o["cost_role"].items(), key=lambda x: -x[1])))
    p("\n## Size per track\n" + "\n".join(f"- {t} {s}: {n}" for (t, s), n in sorted(o["sizes"].items())))
    p("\n## Cause rule matched\n" + "\n".join(f"- {n}: {cnt} ({rx or '-'})" for (n, rx), cnt in sorted(o["cause_rules"].items(), key=lambda x: -x[1])))
    p(f"\n## Escapes (ADR 0032; {ESCAPE_DAYS} days after the merge; file-level, read don't gate)")
    if not o["escapes"]:
        p("no merged run with `pushed`/`merged` events yet")
    for e in o["escapes"]:
        if "skipped" in e:
            p(f"- {e['run']} ({e['repo']}): skipped, {e['skipped']}")
        else:
            p(f"- {e['run']} ({e['repo']}, {e['type']}): {e['files']} files / {e['lines']} lines; rework {e['rework']} lines; "
              f"reverts {e['revert']}; follow-up fixes {e['follow_up_fix']}")


def selftest():
    c = sqlite3.connect(":memory:")
    c.executescript("""
      CREATE TABLE issues (key TEXT, created_at INT, ctx TEXT, size TEXT);
      CREATE TABLE events (seq INTEGER PRIMARY KEY, ts INT, team_id TEXT, kind TEXT, json TEXT);
      CREATE TABLE inbox (team_id TEXT, kind TEXT, created_at INT, body_json TEXT, answer_json TEXT);
      INSERT INTO issues VALUES ('A-1', 100, '{}', 'S'), ('a-pr1', 100, '{"review":{}}', NULL), ('B-1', 100, '{}', NULL);
      INSERT INTO events (ts, team_id, kind, json) VALUES
        (110, 'A-1', 'state', '{"from":"TRIAGE","to":"ESCALATED"}'),
        (120, 'A-1', 'job_finished', '{"role":"lead","cost_usd":2.0,"models":["opus"],"turns":12,"max_turns":60,"out_of_turns":false}'),
        (130, 'A-1', 'state', '{"from":"ESCALATED","to":"CHUNKS"}'),
        (200, 'a-pr1', 'job_finished', '{"role":"verifier","cost_usd":1.0,"models":["opus"]}'),
        (210, 'a-pr1', 'state', '{"from":"REVIEW_LOOP","to":"ESCALATED"}');
      INSERT INTO inbox VALUES
        ('A-1', 'escalation', 109, '{"reason":"no repo chosen"}', NULL),
        ('A-1', 'escalation', 140, '{"reason":"bkt api /x: Error: dial tcp: lookup api"}', NULL),
        ('a-pr1', 'escalation', 208, '{"reason":"verifier ran out of turns; its work so far is committed"}', NULL);
    """)
    o = summarize(c, 0, 1000)
    assert o["runs"] == 3
    assert o["tracks"]["issue"] == {"runs": 2, "clean": 1, "escalations": 2, "costs": [2.0, 0]}, o["tracks"]["issue"]
    assert o["causes"][("issue", "wrong or missing repo")] == 1
    assert o["causes"][("issue", "connection/cli")] == 1, "a card while escalated counts without a state event"
    assert o["turns"][("verifier", "opus")] == 1
    assert o["turns_used"]["lead"] == [(12, 60, False)]
    assert o["cost_state"]["ESCALATED"] == 2.0 and o["cost_role"]["verifier"] == 1.0
    assert cause("package opus-light: unknown field `codex_model`")[0] == "package or config"
    assert cause("error sending request for url (x): client error (Connect): dns error")[0] == "connection/transport"
    assert cause("HTTP 401 Unauthorized")[0] == "connection/auth"
    assert cause("lead blocked: I had no tools")[0] == "agent gave up"
    import tempfile
    with tempfile.TemporaryDirectory() as d:
        g = lambda *a: subprocess.run(["git", "-C", d, "-c", "user.name=t", "-c", "user.email=t@t", *a], check=True, capture_output=True, text=True).stdout.strip()
        def commit(name, text, msg):
            with open(os.path.join(d, name), "w") as f: f.write(text)
            g("add", name); g("commit", "-qm", msg); return g("rev-parse", "HEAD")
        g("init", "-q", "-b", "main"); base = commit("a.txt", "1\n", "base")
        g("checkout", "-qb", "feat-x"); first = commit("a.txt", "1\n2\n", "add 2")
        head = commit("a.txt", "1\n2\n3\n", "review fixes")
        g("checkout", "-q", "main"); g("merge", "-q", "--no-ff", "feat-x", "-m", "Merge feat-x")
        now = int(dt.datetime.now(dt.timezone.utc).timestamp()) - 60
        commit("a.txt", "1\n2\n3\nfixed\n", "fix: off by one in a")
        commit("b.txt", "x\n", "fix: unrelated file")
        commit("a.txt", "1\n", "Revert \"Add two\" (feat-x)")
        r = escape_rules(d, first, head, base, now, "Add two", "feat-x")
        assert r == {"files": 1, "lines": 2, "rework": 1, "revert": 1, "follow_up_fix": 1}, r
    print("selftest ok")


if __name__ == "__main__":
    a = argparse.ArgumentParser()
    a.add_argument("--db", default="data/state.db")
    a.add_argument("--selftest", action="store_true")
    a.add_argument("start", nargs="?")
    a.add_argument("end", nargs="?")
    args = a.parse_args()
    if args.selftest:
        selftest()
        sys.exit()
    if not (args.start and args.end):
        a.error("FROM and TO are required")
    conn = sqlite3.connect(f"file:{args.db}?mode=ro", uri=True)
    report(summarize(conn, day(args.start), day(args.end) + 86400), args.start, args.end)

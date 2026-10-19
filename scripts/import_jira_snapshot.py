"""Jira search result (JSON, markdown bodies) → local tracker issues for the
r2b2-preview profile: scripts/import_jira_snapshot.py <result.json> [out_dir].

Read-only snapshot; re-run to refresh. Comments by the searching user are by_me.
"""
import json
import pathlib
import sys

import yaml

src = json.load(open(sys.argv[1]))
out = pathlib.Path(sys.argv[2] if len(sys.argv) > 2 else "data/preview/issues")
out.mkdir(parents=True, exist_ok=True)
me = src["context"]["atlassianAccountId"]


def text(v):
    return v if isinstance(v, str) else json.dumps(v) if v else ""


for n in src["issues"]["nodes"]:
    f = n["fields"]
    issue = {
        "key": n["key"],
        "summary": f.get("summary") or "",
        "status": (f.get("status") or {}).get("name", ""),
        "description": text(f.get("description")),
        "labels": f.get("labels") or [],
        "url": n.get("webUrl") or "",
        "priority": (f.get("priority") or {}).get("name", ""),
        "priority_rank": int((f.get("priority") or {}).get("id", 0)) or None,
        "created": f.get("created") or "",
        "updated": f.get("updated") or "",
        "due": f.get("duedate") or "",
        "comments": [
            {
                "id": c.get("id", ""),
                "by_me": (c.get("author") or {}).get("accountId") == me,
                "author": (c.get("author") or {}).get("displayName", ""),
                "created": c.get("created", ""),
                "body": text(c.get("body")),
            }
            for c in ((f.get("comment") or {}).get("comments") or [])
        ],
    }
    (out / f"{n['key']}.yaml").write_text(yaml.safe_dump(issue, allow_unicode=True, sort_keys=False, width=120))
print(f"{len(src['issues']['nodes'])} issues → {out}")

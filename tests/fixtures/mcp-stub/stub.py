import json, os, time
from http.server import BaseHTTPRequestHandler, HTTPServer
MODE = os.environ.get("MODE", "ok")
TOOL = {"name": "echo", "description": "echo", "inputSchema": {"type": "object", "properties": {"text": {"type": "string"}}},
        "annotations": {"readOnlyHint": True}}

class H(BaseHTTPRequestHandler):
    def do_GET(self):
        print("REQ GET", self.path, dict(self.headers), flush=True)
        self.send_response(int(MODE) if MODE in ("401", "500") else 404); self.end_headers()

    def do_POST(self):
        body = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        print("REQ", body.get("method"), dict(self.headers), flush=True)
        if MODE in ("401", "500"):
            self.send_response(int(MODE)); self.end_headers(); return
        if "id" not in body:
            self.send_response(202); self.end_headers(); return
        m = body["method"]
        if m == "initialize":
            res = {"protocolVersion": body["params"]["protocolVersion"], "capabilities": {"tools": {}},
                   "serverInfo": {"name": "stub", "version": "0"}}
        elif m == "tools/list":
            res = {"tools": [] if MODE == "empty" else [TOOL]}
        elif m == "tools/call":
            if MODE == "slow":
                time.sleep(90)
            text = "y" * 2_000_000 if MODE == "big" else json.dumps(body["params"].get("arguments"))
            res = {"content": [{"type": "text", "text": text}]}
        else:
            res = {}
        out = json.dumps({"jsonrpc": "2.0", "id": body["id"], "result": res}).encode()
        self.send_response(200); self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(out))); self.end_headers(); self.wfile.write(out)

HTTPServer(("0.0.0.0", 8080), H).serve_forever()

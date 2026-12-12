"""Fake Nebula Home host registry for scripts/host-add-e2e.sh (contract C3 subset).

Usage: fake-host-registry.py <port-file> <log-file> <token>
Binds 127.0.0.1 on a free port, writes the port to <port-file>, appends one
JSON line per request to <log-file>.
"""
import json
import sys
import time
from http.server import BaseHTTPRequestHandler, HTTPServer

port_file, log_file, token = sys.argv[1:4]
hosts = {}


class Handler(BaseHTTPRequestHandler):
    def log_message(self, *args):
        pass

    def reply(self, code, body):
        data = json.dumps(body).encode()
        self.send_response(code)
        self.send_header("content-type", "application/json")
        self.send_header("content-length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)

    def record(self, body=None):
        with open(log_file, "a") as f:
            f.write(json.dumps({"method": self.command, "path": self.path, "body": body}) + "\n")

    def authorized(self):
        if self.headers.get("authorization") == "Bearer " + token:
            return True
        self.reply(401, {"error": "unauthorized"})
        return False

    def do_GET(self):
        self.record()
        if not self.authorized():
            return
        if self.path == "/api/v1/hosts":
            return self.reply(200, {"hosts": sorted(hosts.values(), key=lambda h: h["alias"])})
        self.reply(404, {"error": "not found"})

    def do_PUT(self):
        length = int(self.headers.get("content-length") or 0)
        body = json.loads(self.rfile.read(length) or b"{}")
        self.record(body)
        if not self.authorized():
            return
        prefix = "/api/v1/hosts/"
        if not self.path.startswith(prefix):
            return self.reply(404, {"error": "not found"})
        alias = self.path[len(prefix):]
        now = int(time.time() * 1000)
        row = {"alias": alias, "tailnet_name": None, "os": None, "arch": None, "role": None,
               "tags": [], "nebula_version": None, "projects": [], "added_at": now}
        row.update(hosts.get(alias, {}))
        row.update(body)
        row["updated_at"] = now
        hosts[alias] = row
        self.reply(200, row)


server = HTTPServer(("127.0.0.1", 0), Handler)
with open(port_file, "w") as f:
    f.write(str(server.server_address[1]))
server.serve_forever()

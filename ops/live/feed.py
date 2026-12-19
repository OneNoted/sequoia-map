import json
import time
from http.server import BaseHTTPRequestHandler, HTTPServer


class Feed(BaseHTTPRequestHandler):
    def do_POST(self):
        self.server.repeat = True
        self.send_response(204)
        self.end_headers()

    def do_GET(self):
        if self.path == "/auth/web/me":
            self.server.lookups += 1
            self.send_error(401)
            return
        if self.path == "/lookups":
            self.send_response(200)
            self.end_headers()
            self.wfile.write(str(self.server.lookups).encode())
            return
        if self.path != "/":
            self.send_error(404)
            return
        if not self.server.repeat:
            self.server.poll += 1
        self.server.repeat = False
        number = self.server.poll
        territory = {
            "guild": {
                "uuid": f"guild-{number}",
                "name": f"one-{number}",
                "prefix": "One",
            },
            "acquired": "2026-01-01T00:00:00Z",
            "location": {"start": [0, 0], "end": [2, 2]},
        }
        report = dict(
            territory, guild={"uuid": "fixed", "name": "Report", "prefix": "T"}
        )
        data = json.dumps({"Probe": territory, "Report": report}).encode()
        print(number, time.monotonic(), self.client_address[0], flush=True)
        self.send_response(200)
        self.send_header("Content-Length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)

    def log_message(self, *args):
        pass


server = HTTPServer(("0.0.0.0", 16789), Feed)
server.poll = 0
server.lookups = 0
server.repeat = False
server.serve_forever()

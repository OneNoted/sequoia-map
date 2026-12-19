import itertools
import json
import time
from http.server import BaseHTTPRequestHandler, HTTPServer

polls = itertools.count(1)


class Feed(BaseHTTPRequestHandler):
    def do_GET(self):
        number = next(polls)
        territory = {
            "guild": {"uuid": f"guild-{number}", "name": f"one-{number}", "prefix": "One"},
            "acquired": "2026-01-01T00:00:00Z",
            "location": {"start": [0, 0], "end": [2, 2]},
        }
        report = dict(territory, guild={"uuid": "fixed", "name": "Report", "prefix": "T"})
        data = json.dumps({"Probe": territory, "Report": report}).encode()
        print(number, time.monotonic(), self.client_address[0], flush=True)
        self.send_response(200)
        self.send_header("Content-Length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)

    def log_message(self, *args):
        pass


HTTPServer(("0.0.0.0", 16789), Feed).serve_forever()

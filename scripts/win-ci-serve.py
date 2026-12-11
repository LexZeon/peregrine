# CI helper for scripts\win-ci.cmd: serve one file once over HTTP the way raw.githubusercontent.com serves
# scripts (Content-Type: text/plain; charset=utf-8), so "irm | iex" can be checked without the network.
#   python scripts\win-ci-serve.py FILE PORT
import http.server
import sys

data = open(sys.argv[1], "rb").read()


class Handler(http.server.BaseHTTPRequestHandler):
    def do_GET(self):
        self.send_response(200)
        self.send_header("Content-Type", "text/plain; charset=utf-8")
        self.send_header("Content-Length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)

    def log_message(self, *args):
        pass


server = http.server.HTTPServer(("127.0.0.1", int(sys.argv[2])), Handler)
server.timeout = 60
server.handle_request()

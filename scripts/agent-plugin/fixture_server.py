"""A stand-in MCP server on loopback for scripts/check-agent-plugin.sh.

    python3 -I fixture_server.py PORT_FILE LOG_FILE TOKEN

Writes its port to PORT_FILE, answers what a client asks when it connects, and
writes to LOG_FILE the method of each request that carries TOKEN. A request
without it gets 401. It has no tools and no data.
"""
import json
import os
import sys
from http.server import BaseHTTPRequestHandler
from socketserver import TCPServer

PORT_FILE, LOG_FILE, TOKEN = sys.argv[1:4]


class Handler(BaseHTTPRequestHandler):
    def answer(self, status, body=b""):
        self.send_response(status)
        if body:
            self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def do_POST(self):
        body = self.rfile.read(int(self.headers.get("Content-Length", 0)))
        if self.headers.get("Authorization") != "Bearer " + TOKEN:
            return self.answer(401)
        if self.path != "/mcp":
            return self.answer(404)
        message = json.loads(body)
        method = message.get("method")
        with open(LOG_FILE, "a", encoding="utf-8") as log:
            log.write("%s\n" % method)
        if "id" not in message:
            return self.answer(202)
        reply = {"jsonrpc": "2.0", "id": message["id"]}
        if method == "initialize":
            reply["result"] = {
                "protocolVersion": message["params"]["protocolVersion"],
                "capabilities": {"tools": {}},
                "serverInfo": {"name": "lanternfish-fixture", "version": "0"},
            }
        elif method == "tools/list":
            reply["result"] = {"tools": []}
        else:
            reply["error"] = {"code": -32601, "message": "method not found"}
        return self.answer(200, json.dumps(reply).encode())

    def log_message(self, *args):
        pass


class Server(TCPServer):
    """HTTPServer without its name lookup.

    HTTPServer asks for the name of 127.0.0.1 before it can be used. Where the
    resolver does not answer, that takes many seconds, and nothing here needs it.
    """

    allow_reuse_address = True


server = Server(("127.0.0.1", 0), Handler)
# Renamed when it is complete: whoever sees PORT_FILE can read a whole port.
with open(PORT_FILE + ".new", "w", encoding="utf-8") as f:
    f.write(str(server.server_address[1]))
os.rename(PORT_FILE + ".new", PORT_FILE)
server.serve_forever()

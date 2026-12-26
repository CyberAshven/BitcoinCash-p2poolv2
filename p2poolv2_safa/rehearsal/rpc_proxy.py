#!/usr/bin/env python3
import base64
import json
import sys
import urllib.error
import urllib.request
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

UPSTREAM = "http://127.0.0.1:49401"
LISTEN = ("127.0.0.1", 49404)


def rewrite_chain(payload_bytes: bytes) -> bytes:
    try:
        doc = json.loads(payload_bytes.decode("utf-8"))
    except Exception:
        return payload_bytes
    if isinstance(doc, dict) and isinstance(doc.get("result"), dict):
        if doc["result"].get("chain") == "regtest":
            doc["result"]["chain"] = "chip"
            return json.dumps(doc).encode("utf-8")
    elif isinstance(doc, list):
        changed = False
        for item in doc:
            if isinstance(item, dict) and isinstance(item.get("result"), dict):
                if item["result"].get("chain") == "regtest":
                    item["result"]["chain"] = "chip"
                    changed = True
        if changed:
            return json.dumps(doc).encode("utf-8")
    return payload_bytes


class Handler(BaseHTTPRequestHandler):
    def log_message(self, format, *args):
        pass

    def do_POST(self):
        length = int(self.headers.get("Content-Length", "0"))
        body = self.rfile.read(length)
        is_gbi = False
        try:
            req = json.loads(body.decode("utf-8"))
            if isinstance(req, dict) and req.get("method") == "getblockchaininfo":
                is_gbi = True
            elif isinstance(req, list) and any(
                isinstance(r, dict) and r.get("method") == "getblockchaininfo" for r in req
            ):
                is_gbi = True
        except Exception:
            pass

        headers = {"Content-Type": self.headers.get("Content-Type", "application/json")}
        auth = self.headers.get("Authorization")
        if auth:
            headers["Authorization"] = auth

        upstream_req = urllib.request.Request(
            UPSTREAM + self.path, data=body, headers=headers, method="POST"
        )
        try:
            with urllib.request.urlopen(upstream_req, timeout=60) as resp:
                status = resp.status
                data = resp.read()
        except urllib.error.HTTPError as err:
            status = err.code
            data = err.read()

        if is_gbi and status == 200:
            data = rewrite_chain(data)

        self.send_response(status)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)


if __name__ == "__main__":
    server = ThreadingHTTPServer(LISTEN, Handler)
    print(f"rpc_proxy listening on http://{LISTEN[0]}:{LISTEN[1]} -> {UPSTREAM}", flush=True)
    server.serve_forever()

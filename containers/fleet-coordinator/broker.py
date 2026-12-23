"""One isolated Headscale per pilot fleet. No account or Docker socket."""
import hashlib
import hmac
import json
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import os
from pathlib import Path
import re
import secrets
import ssl
import subprocess
import threading
import time
import uuid

ROOT = Path("/run/pilot")
lock = threading.Lock()
pending = {}
# Invitations are intentionally lost on restart. The primary's one-time
# bootstrap receipt must survive restarts on the persistent volume.
receipt = Path("/data/issued")


def headscale(*args):
    return json.loads(subprocess.check_output(
        ["headscale", *args, "-o", "json"], timeout=8, stderr=subprocess.DEVNULL))


def key(user):
    return headscale("preauthkeys", "create", "--user", str(user),
                     "--expiration", "5m")["key"]


def issue(body, owner, now):
    action = body["action"]
    for digest, (_, expiry) in list(pending.items()):
        if expiry <= now:
            del pending[digest]
    if action == "join" and not owner:
        digest = hashlib.sha256(body["code"].encode()).digest()
        nonce, _ = pending[digest]
        result = dict(primary=receipt.read_text().strip(), key=key(2), nonce=nonce)
        del pending[digest]
        return result
    if not owner:
        raise ValueError()
    if action == "primary":
        with receipt.open("x") as f:
            f.write("pending")
        try:
            return dict(key=key(1))
        except Exception:
            receipt.unlink()
            raise
    primary = body["primary"]
    if not re.fullmatch(r"[a-zA-Z0-9_-]{1,80}", primary) or primary in ("self", "pending"):
        raise ValueError()
    pinned = receipt.read_text().strip()
    if pinned == "pending":
        receipt.write_text(primary)
    elif pinned != primary:
        raise ValueError()
    if action == "invite":
        nonce = str(uuid.UUID(body["nonce"]))
        code = secrets.token_hex(10)
        pending.clear()
        pending[hashlib.sha256(code.encode()).digest()] = (nonce, now + 300)
        return dict(code=code)
    if action == "revoke":
        # Use the stable Headscale ID. A peer can change its own hostname.
        identifier = body["node"]
        if not re.fullmatch(r"[1-9][0-9]{0,19}", identifier):
            raise ValueError()
        node, = [n for n in headscale("nodes", "list")
                 if str(n["id"]) == identifier and str(n["user"]["id"]) == "2"]
        headscale("nodes", "delete", "--force", "--identifier", str(int(node["id"])))
        return dict(revoked=True)
    raise ValueError()


def authorize(header):
    match = re.fullmatch(r"Bearer ([a-f0-9]{64})", header)
    if not match:
        raise ValueError()
    digest = hashlib.sha256(match[1].encode()).hexdigest()
    records = json.loads((ROOT / "credentials.json").read_text())
    # Read the atomically replaced allowlist on every request. Never fall
    # back to the shared pilot credential after a device has been disabled.
    if sum(entry["role"] == "primary" for entry in records.values()) != 1:
        raise ValueError()
    role, = [entry["role"] for entry in records.values()
             if hmac.compare_digest(entry["digest"], digest)]
    if role not in ("primary", "secondary"):
        raise ValueError()
    return role == "primary"


class Handler(BaseHTTPRequestHandler):
    def log_message(self, *_):
        pass

    def setup(self):
        self.request.settimeout(10)
        super().setup()

    def do_POST(self):
        try:
            length = int(self.headers["Content-Length"])
            if self.path != "/pair" or not 0 < length <= 1024:
                raise ValueError()
            header = self.headers.get("Authorization", "")
            data = json.loads(self.rfile.read(length))
            with lock:
                response = issue(data, authorize(header), time.monotonic())
            self.send_response(200)
        except Exception as error:
            print("Refused", type(error).__name__, flush=True)
            response = {"error": "Request refused or expired"}
            self.send_response(400)
        payload = json.dumps(response).encode()
        self.send_header("Content-Length", str(len(payload)))
        self.send_header("Cache-Control", "no-store")
        self.send_header("Content-Type", "application/json")
        self.end_headers()
        self.wfile.write(payload)


if __name__ == "__main__":
    os.umask(0o077)
    if not (ROOT / "credentials.json").is_file():
        raise RuntimeError("Provision this fleet before starting the broker")
    context = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
    context.load_cert_chain(ROOT / "cert.pem", ROOT / "key.pem")
    server = ThreadingHTTPServer(("0.0.0.0", 8443), Handler)
    server.socket = context.wrap_socket(server.socket, server_side=True, do_handshake_on_connect=False)
    server.serve_forever()

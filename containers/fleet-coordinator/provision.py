"""Create private per-device credentials for one isolated Fleet pilot."""
import argparse
import fcntl
import hashlib
import json
import os
from pathlib import Path
import re
import secrets
import tempfile
from urllib.parse import urlsplit


def origin(value):
    parsed = urlsplit(value)
    if (not re.fullmatch(r"https://[a-zA-Z0-9.-]+(?::[0-9]+)?/?", value)
            or not parsed.hostname or parsed.port == 0):
        raise ValueError("Expected an HTTPS origin with a hostname")
    return value.rstrip("/")


def write(path, data):
    with tempfile.NamedTemporaryFile(mode="w", dir=path.parent, delete=False) as f:
        tmp = Path(f.name)
        try:
            json.dump(data, f)
            f.write("\n")
            f.flush()
            os.fsync(f.fileno())
            os.replace(tmp, path)
        finally:
            tmp.unlink(missing_ok=True)


def update(root, action, name, broker=None, server=None, ca=None):
    if not re.fullmatch(r"[A-Za-z0-9][A-Za-z0-9_-]{0,62}", name):
        raise ValueError("Invalid device name")
    if action == "init":
        settings = dict(broker=origin(broker), server=origin(server))
        if ca:
            settings["ca"] = ca
        root.mkdir(mode=0o700)
        for folder in ["pilot", "devices"]:
            (root / folder).mkdir(mode=0o700)
        write(root / "settings.json", settings)
    if root.is_symlink() or root.stat().st_mode & 0o077:
        raise ValueError("Use an owner-only provisioning directory")
    registry = root / "pilot/credentials.json"
    with (root / "settings.json").open() as f:
        fcntl.flock(f, fcntl.LOCK_EX)
        settings = json.load(f)
        records = {} if action == "init" else json.loads(registry.read_text())
        if action == "disable":
            if records[name]["role"] != "secondary":
                raise ValueError("Cannot disable the primary here")
            del records[name]
        else:
            if name in records or action not in ("init", "add"):
                raise ValueError("Device already enrolled or invalid action")
            role = "primary" if action == "init" else "secondary"
            token = secrets.token_hex(32)
            device = dict(settings, role=role, token=token, approval=secrets.token_hex(24))
            output = root / "devices" / name
            output.mkdir(mode=0o700)
            write(output / "fleet.json", device)
            records[name] = dict(role=role, digest=hashlib.sha256(token.encode()).hexdigest())
        write(registry, records)


if __name__ == "__main__":
    os.umask(0o077)
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("directory", type=Path)
    actions = parser.add_subparsers(dest="action", required=True)
    for operation in ("init", "add", "disable"):
        command = actions.add_parser(operation)
        command.add_argument("name")
        if operation == "init":
            command.add_argument("--broker", required=True)
            command.add_argument("--server", required=True)
            command.add_argument("--ca", help="Broker CA path inside the receiver container")
    args = vars(parser.parse_args())
    try:
        update(args.pop("directory"), **args)
    except (ValueError, OSError, KeyError) as error:
        parser.error(str(error))

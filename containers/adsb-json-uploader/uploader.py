"""Upload a local-only readsb snapshot to one explicitly selected network."""

import base64
import gzip
import http.client
import json
import math
import os
import re
import stat
import sys
import time
from email.utils import parsedate_to_datetime
from pathlib import Path

SOURCE = Path("/run/receiver")
SECRETS = Path("/run/secrets")
INTERVAL = 5


def read_file(path, limit, *, private=False):
    fd = os.open(path, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK)
    with os.fdopen(fd, "rb") as stream:
        meta = os.fstat(fd)
        if not stat.S_ISREG(meta.st_mode) or meta.st_size > limit:
            raise ValueError("expected a bounded regular file")
        if private and (meta.st_uid != os.geteuid() or meta.st_mode & 0o077):
            raise ValueError("expected a private credential")
        content = stream.read(limit + 1)
        if len(content) > limit:
            raise ValueError("file too large")
        return content


def credential(network):
    patterns = {"flightwatch": rb"fwf_[A-Za-z0-9_-]{20,100}", "voydar": rb"sbk_[0-9a-f]{48}"}
    pattern = patterns[network]
    value = read_file(SECRETS / network, 256, private=True).removesuffix(b"\n")
    if not re.fullmatch(pattern, value):
        raise ValueError("invalid credential")
    return value


def unique_keys(pairs):
    result = dict(pairs)
    if len(result) != len(pairs):
        raise ValueError("duplicate fields")
    return result


def read_object(filename):
    obj = json.loads(read_file(SOURCE / filename, 4 * 1024 * 1024), object_pairs_hook=unique_keys)
    if not isinstance(obj, dict):
        raise ValueError("expected a JSON object")
    return obj


def number(value, low, high):
    return type(value) in (float, int) and low <= value <= high


def direct_position(row, max_age):
    # Require positive provenance. A missing source label is ambiguous.
    if not isinstance(row, dict) or row.get("type") != "adsb_icao":
        return None
    if row.get("mlat") != [] or row.get("tisb") != []:
        return None
    if any(key in row for key in ("remote", "rId", "receiverId", "recentReceiverIds", "source")):
        return None
    addr = row.get("hex")
    if not isinstance(addr, str) or not re.fullmatch("[0-9a-fA-F]{6}", addr):
        return None
    required = {"lat": (-90, 90), "lon": (-180, 180), "seen": (0, max_age), "seen_pos": (0, max_age)}
    if not all(number(row.get(key), *limits) for key, limits in required.items()):
        return None

    # Never forward raw objects, even from our own decoder.
    result = {key: row[key] for key in ("hex", "type", "mlat", "tisb", *required)}
    for key, limits in {
        "alt_baro": (-2000, 130000), "alt_geom": (-2000, 130000),
        "gs": (0, 2500), "track": (0, 360), "baro_rate": (-33000, 33000),
        "messages": (1, 2**32 - 1), "rssi": (-100, 0),
    }.items():
        if number(row.get(key), *limits):
            result[key] = row[key]
    if row.get("alt_baro") == "ground":
        result["alt_baro"] = "ground"
    for key, pattern in (("flight", r"[A-Z0-9 ]{1,8}"), ("squawk", r"[0-7]{4}")):
        if isinstance(row.get(key), str) and re.fullmatch(pattern, row[key]):
            result[key] = row[key]
    return result


def snapshot(now):
    data = read_object("aircraft.json")
    total = read_object("stats.json")["total"]
    stamp = data["now"]
    if not number(stamp, now - 10, now + 1):
        raise ValueError("stale aircraft data")
    if not isinstance(total, dict) or not number(total.get("end"), now - 25, now + 1):
        raise ValueError("stale decoder statistics")
    if not number(total.get("start"), 1, min(stamp, total["end"])):
        raise ValueError("inconsistent decoder timestamps")
    # readsb omits local in network-only mode and adds remote in network mode.
    local = total.get("local")
    if "remote" in total or not isinstance(local, dict):
        raise ValueError("requires an isolated SDR decoder")
    counts = local.get("accepted")
    if not (isinstance(counts, list) and all(type(n) is int and n >= 0 for n in counts) and sum(counts)):
        raise ValueError("no local messages")
    if not isinstance(data["aircraft"], list) or type(data["messages"]) is not int or data["messages"] < 0:
        raise ValueError("invalid aircraft data")

    age = min(15, stamp - total["start"])
    positions = [p for row in data["aircraft"] if (p := direct_position(row, age))]
    if not positions:
        return stamp, None
    payload = {"now": stamp, "messages": data["messages"], "aircraft": positions}
    raw = json.dumps(payload, separators=(",", ":"), allow_nan=False).encode()
    return stamp, gzip.compress(raw, compresslevel=4, mtime=0)


def post(network, key, body):
    if network == "flightwatch":
        host, path = "getflightwatch.com", "/api/feed"
        headers = {"Authorization": "Bearer " + key.decode("ascii"), "Content-Type": "application/gzip"}
    elif network == "voydar":
        host, path = "receiver.voydar.com", "/v1/beacon/adsb"
        headers = {
            "Authorization": "Basic " + base64.b64encode(b"voydar:" + key).decode("ascii"),
            "Content-Type": "application/json", "Content-Encoding": "gzip",
        }
    else:
        raise ValueError("unknown destination")
    headers["User-Agent"] = "Airwaves-OS-ADSB/1.0"
    # HTTPSConnection verifies the certificate and hostname and never follows redirects.
    conn = http.client.HTTPSConnection(host, timeout=20)
    try:
        conn.request("POST", path, body, headers)
        with conn.getresponse() as response:
            return response.status, response.getheader("Retry-After")
    finally:
        conn.close()


def retry_delay(failures, retry_after):
    delay = min(300, 10 * 2 ** min(failures - 1, 5))
    if retry_after:
        try:
            if retry_after.isascii() and retry_after.isdecimal():
                requested = int(retry_after)
            else:
                requested = math.ceil(parsedate_to_datetime(retry_after).timestamp() - time.time())
            return max(delay, min(requested, 86400))
        except (ValueError, TypeError, OverflowError, OSError):
            pass
    return delay


def run(network):
    last_stamp = 0
    failures = 0
    while True:
        try:
            key = credential(network)
        except (OSError, ValueError):
            print("Missing or invalid private credential. Upload stopped.", file=sys.stderr)
            return 2
        try:
            stamp, body = snapshot(time.time())
        except (OSError, KeyError, ValueError, RecursionError, OverflowError):
            print("Waiting for fresh local-only decoder files.", file=sys.stderr)
            time.sleep(15)
            continue
        if body is None or stamp <= last_stamp:
            time.sleep(INTERVAL)
            continue
        last_stamp = stamp  # Never replay a snapshot after an uncertain delivery.
        try:
            code, retry_after = post(network, key, body)
        except (OSError, http.client.HTTPException):
            code, retry_after = 0, None
        if code == 200 or (network == "voydar" and code == 202):
            failures = 0
            time.sleep(INTERVAL)
        elif code in (0, 408, 425, 429) or 500 <= code < 600:
            failures += 1
            delay = retry_delay(failures, retry_after)
            print(f"Upload unavailable. Retrying in {delay} seconds.", file=sys.stderr)
            time.sleep(delay)
        else:
            print("Upload refused. Check station enrollment and credentials.", file=sys.stderr)
            return 1


def main(args):
    if len(args) != 3 or args[:2] != ["--local-sdr-only", "--share-with"] or args[2] not in ("flightwatch", "voydar"):
        print("Use --local-sdr-only --share-with flightwatch or --local-sdr-only --share-with voydar.",
              file=sys.stderr)
        return 2
    os.environ.pop("SSLKEYLOGFILE", None)
    return run(args[2])


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))

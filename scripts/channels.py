#!/usr/bin/env python3
"""Keep the release channels in order: stable <= beta <= dev.

Every change flows dev -> beta -> stable. Stable is never ahead of beta or
dev, and anything that reaches stable is also in beta and dev. This script
checks that and moves beta and dev forward when stable moves.

Usage:
  scripts/channels.py check              # exit 1 when a channel is behind stable,
                                         # dev is behind beta, or stable/beta
                                         # has no releases/notes.json entry
  scripts/channels.py sync               # copy stable into beta and dev (and beta
                                         # into dev) wherever they are behind
  scripts/channels.py can-pin dev 1.0.47-dev.140
                                         # exit 0 when pinning that image tag
                                         # would not move the channel backward

A channel's version is its manager image tag when that is a version
(1.0.46, 1.0.47-dev.140), else the manager version. Versions compare as
semver, so 1.0.46-dev.138 is older than the 1.0.46 release.
"""
import json
import re
import sys

CHANNELS = ("stable", "beta", "dev")  # most stable first
SEMVER = re.compile(r"^v?(\d+)\.(\d+)\.(\d+)(?:-([0-9A-Za-z.-]+))?(?:\+.*)?$")


def parse(v):
    m = SEMVER.match(str(v or "").strip())
    if not m:
        return None
    pre = m.group(4)
    ids = tuple((0, int(p), "") if p.isdigit() else (1, 0, p)
                for p in pre.split(".")) if pre else None
    return (int(m.group(1)), int(m.group(2)), int(m.group(3))), ids


def cmp(a, b):
    """semver compare of two version strings; None when either is invalid."""
    pa, pb = parse(a), parse(b)
    if pa is None or pb is None:
        return None
    if pa[0] != pb[0]:
        return -1 if pa[0] < pb[0] else 1
    # Same base: a release outranks its prereleases.
    if pa[1] == pb[1]:
        return 0
    if pa[1] is None:
        return 1
    if pb[1] is None:
        return -1
    return -1 if pa[1] < pb[1] else 1


def load(channel):
    with open(f"releases/{channel}.json") as f:
        return json.load(f)


def save(channel, m):
    with open(f"releases/{channel}.json", "w") as f:
        f.write(json.dumps(m, indent=2) + "\n")


def version_of(m):
    mgr = m["components"]["manager"]
    tag = mgr.get("tag", "")
    return tag if parse(tag) else mgr["version"]


def note_versions():
    """Versions that have an entry in releases/notes.json."""
    try:
        with open("releases/notes.json") as f:
            return {r["version"] for r in json.load(f).get("releases", [])}
    except FileNotFoundError:
        return set()


def problems():
    v = {c: version_of(load(c)) for c in CHANNELS}
    out = []
    for lower, higher in (("stable", "beta"), ("stable", "dev"), ("beta", "dev")):
        if cmp(v[higher], v[lower]) == -1:
            out.append(f"{higher} ({v[higher]}) is behind {lower} ({v[lower]})")
    # Released versions need plain-language notes for the Updates page.
    noted = note_versions()
    for c in ("stable", "beta"):
        os_version = load(c)["os_version"]
        if os_version not in noted:
            out.append(f"{c} ({os_version}) has no entry in releases/notes.json")
    return v, out


def promote(src, dst):
    """Copy channel `src` into channel `dst`, keeping dst's channel name and
    never lowering a compose/catalog revision dst's devices already have."""
    s, d = load(src), load(dst)
    m = json.loads(json.dumps(s))
    m["channel"] = dst
    for name in ("compose", "catalog"):
        sc, dc = m["components"][name], d["components"].get(name, {})
        sv, dv = str(sc.get("version", "")), str(dc.get("version", ""))
        if sv.isdigit() and dv.isdigit() and int(dv) > int(sv):
            if sc.get("sha256") == dc.get("sha256"):
                sc["version"] = dv  # same file: keep the number dst devices have
            else:
                sc["version"] = str(int(dv) + 1)  # new file must outrank it
    save(dst, m)
    print(f"{dst}: {version_of(d)} -> {version_of(m)} (from {src})")


def sync():
    moved = False
    for src, dst in (("stable", "beta"), ("stable", "dev"), ("beta", "dev")):
        if cmp(version_of(load(dst)), version_of(load(src))) == -1:
            promote(src, dst)
            moved = True
    if not moved:
        print("beta and dev are not behind stable; nothing to do")


def main():
    if len(sys.argv) < 2:
        sys.exit(__doc__)
    cmd = sys.argv[1]
    if cmd == "check":
        v, bad = problems()
        print("  ".join(f"{c}={v[c]}" for c in CHANNELS))
        for p in bad:
            print(f"::error::{p}. Changes flow dev -> beta -> stable: run "
                  "scripts/channels.py sync (see AGENTS.md).")
        sys.exit(1 if bad else 0)
    elif cmd == "sync":
        sync()
    elif cmd == "can-pin" and len(sys.argv) == 4:
        channel, tag = sys.argv[2], sys.argv[3]
        current = version_of(load(channel))
        floors = [current] + [version_of(load(c))
                              for c in CHANNELS[:CHANNELS.index(channel)]]
        for f in floors:
            if cmp(tag, f) == -1:
                print(f"not pinning {channel} to {tag}: older than {f}")
                sys.exit(1)
        print(f"{channel}: {current} -> {tag} is not a step back")
    else:
        sys.exit(__doc__)


if __name__ == "__main__":
    main()

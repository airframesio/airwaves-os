#!/usr/bin/env bash
#
# Build ipxe.efi for the x86_64 network installer: iPXE snponly.efi from a
# pinned source commit with netinstall/ipxe/embed.ipxe built in.
#
#   netinstall/ipxe/build.sh <out file>
#
# Needs git, gcc, make, perl and liblzma-dev. Stock snponly.efi (Debian's ipxe
# package) has no script, so under a router's own Network Boot its DHCP gets
# ipxe.efi again and loops; the built-in script stops that. See docs/NETBOOT.md.
set -euo pipefail

IPXE_REPO="https://github.com/ipxe/ipxe.git"
IPXE_COMMIT="21f9cda4d5fdaa3ccb211bdc1e19ecad391fd6af"   # master, 2026-11-25

HERE="$(cd "$(dirname "$0")" && pwd)"
OUT="${1:?usage: $0 <out file>}"
case "$OUT" in /*) ;; *) OUT="$PWD/$OUT" ;; esac

WORK="$(mktemp -d)"
trap 'rm -rf "$WORK"' EXIT
git -C "$WORK" init -q ipxe
git -C "$WORK/ipxe" fetch -q --depth 1 "$IPXE_REPO" "$IPXE_COMMIT"
git -C "$WORK/ipxe" checkout -q FETCH_HEAD

# Commands the script uses that are not on by default: none today (dhcp,
# chain, sleep, iseq, isset, inc, set, clear and reboot are all built in).
# Keep it that way so the binary stays close to upstream.
make -C "$WORK/ipxe/src" -j"$(nproc)" bin-x86_64-efi/snponly.efi \
    EMBED="$HERE/embed.ipxe" NO_WERROR=1 >"$WORK/make.log" 2>&1 \
    || { tail -n 40 "$WORK/make.log" >&2; exit 1; }
install -D -m 0644 "$WORK/ipxe/src/bin-x86_64-efi/snponly.efi" "$OUT"
echo "==> $OUT ($(du -h "$OUT" | cut -f1)), iPXE ${IPXE_COMMIT:0:12} with embed.ipxe"

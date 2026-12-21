#!/usr/bin/env bash
# Run with the compiled manager on PATH. No real network or credentials.
set -euo pipefail
cd "$(dirname "$0")/.."
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
mkdir "$tmp"/{bin,a,b,c}
export PATH="$tmp/bin:$PATH"
cat > "$tmp/bin/tailscale" <<'SH'
#!/bin/sh
test "$1" = status || exit 1
echo '{"BackendState":"Running","Self":{"ID":"node-one"}}'
SH
chmod +x "$tmp/bin/tailscale"
export AIRWAVES_CONFIG_DIR="$tmp/a"
printf 'fixture-primary\n' | ./fleet-enroll self
invite=$(printf 'fixture-secondary\n' | ./fleet-enroll invite)
test ! -s "$tmp/a/fleet-vpn/server" || test -z "$(cat "$tmp/a/fleet-vpn/server")"
! grep -r -q fixture-secondary "$tmp/a"
export AIRWAVES_CONFIG_DIR="$tmp/b"
printf '%s\n' "$invite" | ./fleet-enroll join
test "$(cat "$tmp/b/fleet-vpn/primary")" = node-one
test "$(cat "$tmp/b/fleet-vpn/auth-key")" = fixture-secondary
test -z "$(cat "$tmp/b/fleet-vpn/server")"
if printf '%s\n' "$invite" | ./fleet-enroll join; then exit 1; fi
export AIRWAVES_CONFIG_DIR="$tmp/c"
if printf 'garbage\n' | ./fleet-enroll join; then exit 1; fi
test ! -d "$tmp/c/fleet-vpn"
# Exercise the startup wrapper with a newline-only coordinator file.
export AIRWAVES_CONFIG_DIR="$tmp/a"
export RUNTIME_DIRECTORY="$tmp/run"
cat > "$tmp/bin/tailscale" <<'SH'
#!/bin/sh
test "$1" = up || exit 1
case "$*" in *--login-server*) exit 1;; esac
touch "$AIRWAVES_CONFIG_DIR/hosted"
SH
cat > "$tmp/bin/tailscaled" <<'SH'
#!/bin/sh
sleep 10
SH
cat > "$tmp/bin/airwaves-manager" <<'SH'
#!/bin/sh
for i in 1 2 3 4 5; do
  if [ -f "$AIRWAVES_CONFIG_DIR/hosted" ] && [ ! -f "$AIRWAVES_CONFIG_DIR/fleet-vpn/auth-key" ]; then exit 0; fi
  sleep 1
done
exit 1
SH
chmod +x "$tmp"/bin/*
python3 - <<'PY'
import os, signal, subprocess
p=subprocess.Popen(["sh","fleet-entrypoint.sh"], start_new_session=True)
try:
    assert p.wait(timeout=8)==0
finally:
    try: os.killpg(p.pid, signal.SIGTERM)
    except ProcessLookupError: pass
PY
echo "Invitation checks passed"

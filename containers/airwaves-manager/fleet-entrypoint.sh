#!/bin/sh
# The VPN has its own identity and never changes host DNS, routes or SSH.
set -eu
dir="${AIRWAVES_CONFIG_DIR:-/etc/airwaves}/fleet-vpn"
if [ -d "$dir" ] || [ -f /run/secrets/fleet.json ]; then
  (
    while [ ! -d "$dir" ]; do sleep 2; done
    umask 077
    chmod 700 "$dir"
    mkdir -p "${RUNTIME_DIRECTORY:-/run/tailscale}"
    while :; do
      tailscaled --tun=userspace-networking --state="$dir/state" \
        --outbound-http-proxy-listen=127.0.0.1:10555 --no-logs-no-support &
      pid=$!
      sleep 2
      if [ -s "$dir/auth-key" ]; then
        set -- --accept-dns=false --accept-routes=false --timeout=30s \
          --auth-key="file:$dir/auth-key"
        if [ -s "$dir/hostname" ]; then
          set -- "$@" --hostname="$(cat "$dir/hostname")"
        fi
        if [ -s "$dir/server" ]; then
          server=$(cat "$dir/server")
          case "$server" in
            "") ;; # Hosted Tailscale, including a newline-only server file.
            https://*) set -- "$@" --login-server="$server" ;;
            *) echo 'Fleet VPN requires an HTTPS coordinator' >&2; exit 1 ;;
          esac
        fi
        if tailscale up "$@" >/dev/null 2>&1; then
          rm -f "$dir/auth-key"
        else
          echo 'Fleet VPN enrollment failed. Check the coordinator and key.' >&2
          kill "$pid" || true
          wait "$pid" || true
          sleep 30
          continue
        fi
      fi
      # A primary only dials. Never expose the normal manager router.
      if [ -s "$dir/primary" ] && [ "$(cat "$dir/primary")" != self ]; then
        until timeout 15 tailscale serve --bg --yes --tcp=9443 --proxy-protocol=1 tcp://127.0.0.1:10556; do
          kill -0 "$pid" 2>/dev/null || break
          sleep 10
        done
      fi
      wait "$pid" || true
      sleep 5
    done
  ) &
fi
exec airwaves-manager "$@"

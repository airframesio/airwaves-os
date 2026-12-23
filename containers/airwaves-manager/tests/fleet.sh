#!/usr/bin/env bash
# Disposable Linux CI only. Separate bridges force traffic through Headscale's
# local DERP. No real account, Docker socket, published port or public relay.
set -euo pipefail
cd "$(git rev-parse --show-toplevel)"
work=$(mktemp -d)
prefix=aw-${RANDOM}-$$
a=$prefix-primary
b=$prefix-secondary
hs=$prefix-hs
cleanup() {
  if [ "$?" -ne 0 ]; then
    for node in "$a" "$b" "$hs"; do docker logs "$node" 2>&1 | tail -35 || :; done
  fi
  docker rm -f "$a" "$b" "$hs" >/dev/null 2>&1 || :
  docker network rm "$a" "$b" >/dev/null 2>&1 || :
  kill "$stub" || :
  sudo rm -rf "$work"
}
python3 - "$work/docker.sock" <<'PY' &
import sys, socketserver, http.server
class Mock(http.server.BaseHTTPRequestHandler):
    def do_GET(self):
        body=b'OK' if self.path.endswith('/_ping') else b'[]'
        self.send_response(200)
        self.send_header('content-length',str(len(body)))
        self.end_headers()
        self.wfile.write(body)
    do_HEAD=do_GET
    def log_message(self,*args): pass
socketserver.UnixStreamServer(sys.argv[1],Mock).serve_forever()
PY
stub=$!
trap cleanup EXIT
mkdir "$work/hs"
openssl req -new -newkey rsa:2048 -nodes -x509 -days 1 -subj /CN=coord.test \
  -addext 'subjectAltName=DNS:coord.test' -keyout "$work/hs/key.pem" -out "$work/hs/ca.pem" 2>/dev/null
cat > "$work/hs/config.yaml" <<'YAML'
server_url: https://coord.test
listen_addr: 0.0.0.0:443
tls_cert_path: /etc/headscale/ca.pem
tls_key_path: /etc/headscale/key.pem
disable_check_updates: true
noise:
  private_key_path: /var/lib/headscale/noise.key
prefixes:
  v4: 100.64.0.0/10
  v6: fd7a:115c:a1e0::/48
derp:
  server:
    enabled: true
    region_id: 999
    region_code: local
    region_name: Local
    stun_listen_addr: "0.0.0.0:3478"
    private_key_path: /var/lib/headscale/derp.key
    automatically_add_embedded_derp_region: true
  urls: []
  paths: []
  auto_update_enabled: false
database:
  type: sqlite
  sqlite:
    path: /var/lib/headscale/db.sqlite
dns:
  magic_dns: true
  base_domain: nodes.test
  override_local_dns: false
node:
  ephemeral:
    inactivity_timeout: 30m
YAML
for node in "$a" "$b"; do
  docker network create --internal "$node"
  mkdir "$work/$node"
  jq --arg node "$node" '.device.id=$node | .device.name=$node' \
    armbian/userpatches/extensions/airwaves-os/config/templates/config.json.template > "$work/$node/config.json"
  docker run -d --name "$node" --network "$node" -e SSL_CERT_FILE=/ca.pem \
    -v "$work/hs/ca.pem:/ca.pem:ro" -v "$work/$node:/etc/airwaves" \
    -v "$work/docker.sock:/var/run/docker.sock" fleet-test
done
docker run -d --name "$hs" --network "$a" --network-alias coord.test --user 0:0 \
  -v "$work/hs:/etc/headscale:ro" headscale/headscale:0.29.5 serve
docker network connect --alias coord.test "$b" "$hs"
retry() { for _ in {1..35}; do if "$@"; then return 0; fi; sleep 2; done; return 1; }
headscale() { docker exec "$hs" headscale "$@"; }
key() { headscale preauthkeys create --user 1 --expiration 15m -o json | jq -er .key; }
api() { local node=$1 path=$2; shift 2; docker exec "$node" curl -fsS --max-time 10 "http://localhost:8080/api/v1/$path" "$@"; }
ready() { api "$1" fleet | jq -e '.vpn.ready == true' >/dev/null; }
paired() { api "$a" fleet | jq -e --arg id "$b" 'any(.peers[]; .id==$id and .vpn_id!=null and .status=="online")' >/dev/null; }
# Check the underlying tunnel separately because a paused manager always reports ready=false.
paused_after_restart() {
  docker exec "$1" tailscale status --json | jq -e --arg id "$3" '
    .BackendState == "Running" and .Self.Online == true and .Self.ID == $id' >/dev/null || return 1
  api "$1" fleet | jq -e --arg role "$2" --arg id "$3" '
    .vpn.role == $role and .vpn.node_id == $id and
    .vpn.paused == true and .vpn.ready == false' >/dev/null
}
retry headscale users create fleet
key | docker exec -i "$a" fleet-enroll self https://coord.test
docker restart "$a"
retry ready "$a"
key | docker exec -i "$a" fleet-enroll invite | docker exec -i "$b" fleet-enroll join
docker restart "$b"
retry ready "$b"
retry paired
echo "Paired with a one-time invitation"
primary_id=$(api "$a" fleet | jq -er '.vpn.node_id | strings | select(length > 0)')
secondary_id=$(api "$b" fleet | jq -er '.vpn.node_id | strings | select(length > 0)')
api "$a" fleet/vpn/pause -X POST | jq -e .paused
api "$a" fleet | jq -e '.vpn.paused and (.peers[0].status=="offline")'
docker restart "$a"
retry paused_after_restart "$a" primary "$primary_id"
api "$a" fleet | jq -e --arg id "$secondary_id" 'any(.peers[]; .vpn_id==$id and .status=="offline")'
api "$a" fleet/vpn/resume -X POST | jq -e '.paused==false'
retry paired
if api "$a" messages/ingest -H 'Content-Type: application/json' -d '[]'; then
  echo 'Unexpected plaintext ingest' >&2; exit 1
fi
if api "$b" fleet/pair -H 'Content-Type: application/json' -d '{"ip":"127.0.0.1"}'; then
  echo 'Secondary was allowed to pair' >&2; exit 1
fi
docker restart "$a" "$b"
retry paired
api "$b" forwarding/config -X PUT -H 'Content-Type: application/json' \
  -d '{"enabled":true,"target_ip":"fleet-vpn","target_port":9443,"mode":"all","decoders":[]}'
received() {
  sudo python3 - "$(docker inspect -f '{{.State.Pid}}' "$b")" <<'PY'
import subprocess,sys
subprocess.run(['nsenter','-t',sys.argv[1],'-n','python3','-c',
 'import socket;socket.socket(socket.AF_INET,socket.SOCK_DGRAM).sendto(b\'{"label":"H1","text":"vpn-test"}\',("127.0.0.1",5555))'],check=True)
PY
  api "$a" messages | jq -e --arg id "$b" 'any(.[]; .source_node==$id and .metadata.text=="vpn-test")' >/dev/null
}
retry received
api "$a" "fleet/$b" -X DELETE | jq -e '.secondary_paused==true'
api "$b" fleet | jq -e '.vpn.paused==true'
docker restart "$b"
retry paused_after_restart "$b" secondary "$secondary_id"
sleep 5
api "$a" fleet | jq -e '.peers==[]'

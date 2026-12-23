#!/usr/bin/env bash
# Private test bridges only, no host ports or production credentials.
set -euo pipefail
cd "$(git rev-parse --show-toplevel)"
umask 077
work=$(mktemp -d)
d=containers/fleet-coordinator
id=pilot-$$-$RANDOM
a=$id-primary
b=$id-secondary
hs=$id-headscale
broker=$id-broker
cleanup() {
  if [ "$?" != 0 ]; then
    for n in "$a" "$b" "$hs" "$broker"; do docker logs "$n" 2>&1 | tail -8 || :; done
  fi
  docker rm -f "$a" "$b" "$hs" "$broker" "$id-mock" >/dev/null 2>&1 || :
  docker network rm "$a" "$b" >/dev/null 2>&1 || :
  docker volume rm "$id" "$id-mock" "$id-data" >/dev/null 2>&1 || :
  rm -rf "$work"
}
trap cleanup EXIT
retry(){ for _ in {1..50}; do if "$@"; then return 0; fi; sleep 2; done; return 1; }
mkdir "$work/hs" "$work/pilot"
cp "$d/config.yaml" "$d/acl.json" "$work/hs/"
for pair in hs:coord pilot:broker; do
  dir=$work/${pair%:*}
  name=${pair#*:}.test
  openssl req -newkey rsa:2048 -nodes -x509 -days 1 -subj "/CN=$name" \
    -addext "subjectAltName=DNS:$name" -addext 'basicConstraints=CA:FALSE' \
    -keyout "$dir/key.pem" -out "$dir/cert.pem" 2>/dev/null
done
cp "$work/hs/cert.pem" "$work/hs/ca.pem"
openssl rand -hex 32 > "$work/pilot/owner"
openssl rand -hex 32 > "$work/pilot/receiver"
docker network create --internal "$a"
docker network create --internal "$b"
docker run --rm -d --name "$hs" --network "$a" --network-alias coord.test -v "$id:/shared" \
  -v "$work/hs:/etc/headscale:ro" headscale/headscale:0.29.5 serve
docker network connect --alias coord.test "$b" "$hs"
hscli(){ docker exec "$hs" headscale "$@"; }
retry hscli users create primary
hscli users create secondary
docker run -d --name "$broker" --network "$a" --network-alias broker.test \
  -v "$id:/shared" -v "$work/pilot:/run/pilot:ro" -v "$work/hs/config.yaml:/etc/headscale/config.yaml:ro" \
  -v "$id-data:/data" aw-fleet-pilot:dev
docker network connect --alias broker.test "$b" "$broker"
docker run --rm -d --name "$id-mock" --network none -v "$id-mock:/mock" \
  --entrypoint python aw-fleet-pilot:dev -c '
import socketserver,http.server
class Handler(http.server.BaseHTTPRequestHandler):
 def log_message(self,*args): pass
 def do_GET(self):
  body=b"OK" if self.path.endswith("/_ping") else b"[]"
  self.send_response(200)
  self.send_header("content-length",str(len(body)))
  self.end_headers()
  if self.command=="GET": self.wfile.write(body)
 do_HEAD=do_GET
socketserver.UnixStreamServer("/mock/docker.sock",Handler).serve_forever()'
api(){ local node=$1 path=$2; shift 2; docker exec "$node" curl --fail-with-body -sS --max-time 18 "http://localhost:8080/api/v1/$path" "$@"; }
managed(){
  local node=$1
  api "$node" fleet/vpn/managed -H "X-Fleet-Approval: $(cat "$work/$node.approval")" -H 'Content-Type: application/json' -d "$2"
}
for node in "$a" "$b"; do
  role=${node##*-}
  token=owner
  if [ "$node" = "$b" ]; then token=receiver; fi
  openssl rand -hex 24 > "$work/$node.approval"
  jq -n --arg role "$role" --arg approval "$(cat "$work/$node.approval")" --arg token "$(cat "$work/pilot/$token")" \
    '{role:$role,approval:$approval,token:$token,ca:"/broker.pem",broker:"https://broker.test:8443",server:"https://coord.test"}' > "$work/$node.json"
  jq --arg node "$node" '.device.id=$node | .device.name=$node' \
    armbian/userpatches/extensions/airwaves-os/config/templates/config.json.template > "$work/$node.config"
  docker run -d --name "$node" --network "$node" -e SSL_CERT_FILE=/ca.pem \
    -v "$work/hs/ca.pem:/ca.pem:ro" -v "$work/pilot/cert.pem:/broker.pem:ro" \
    -v "$work/$node.json:/run/secrets/fleet.json:ro" -v "$work/$node.config:/config.json:ro" \
    -v "$id-mock:/mock" --entrypoint sh "${MANAGER_IMAGE:-aw-fleet-manager:dev}" \
    -c 'mkdir -p /etc/airwaves; until test -S /mock/docker.sock; do sleep 1; done; ln -sf /mock/docker.sock /var/run/docker.sock; test -e /etc/airwaves/config.json || cp /config.json /etc/airwaves/config.json; exec sh /usr/local/bin/fleet-entrypoint.sh'
  retry api "$node" fleet | jq -e --arg role "$role" ' .managed_role == $role'
done
if api "$a" fleet/vpn/managed -H 'Content-Type: application/json' -d '{"action":"primary"}'; then exit 1; fi
managed "$a" '{"action":"primary"}' | jq -e .accepted
ready(){ api "$1" fleet | jq -e '.vpn.ready==true' >/dev/null; }
retry ready "$a"
code=$(managed "$a" '{"action":"invite"}' | jq -er .code)
managed "$b" "{\"action\":\"join\",\"code\":\"$code\"}" | jq -e .accepted
retry ready "$b"
paired(){ api "$a" fleet | jq -e --arg b "$b" 'any(.peers[]; .id==$b and .status=="online")' >/dev/null; }
retry paired
echo 'Managed pairing passed'
# Queue events with the primary offline. Verify a real receiver restart
# recovers the snapshot before bringing the primary back.
api "$b" forwarding/config -X PUT -H 'Content-Type: application/json' \
  -d '{"enabled":true,"target_ip":"fleet-vpn","target_port":9443,"mode":"all","decoders":[]}' >/dev/null
api "$b" fleet/vpn/checkpoint -X PUT -H 'Content-Type: application/json' -d true | jq -e '.persist_queue and .enabled and .mode=="all"'
docker stop -t 1 "$a"
docker run --rm --network "container:$b" --entrypoint python aw-fleet-pilot:dev -c '
import socket,json
socket.socket(socket.AF_INET,socket.SOCK_DGRAM).sendto(json.dumps({"label":"H1","text":"pilot-buffer"}).encode(),("127.0.0.1",5555))'
queued(){ api "$b" fleet | jq -e '.vpn.queued > 0' >/dev/null; }
retry queued
for setting in false true; do
  api "$b" fleet/vpn/checkpoint -X PUT -H 'Content-Type: application/json' -d "$setting" |
    jq -e --argjson setting "$setting" '.persist_queue == $setting and .enabled and .mode=="all"'
  queued
done
retry docker exec "$b" test -s /etc/airwaves/fleet-vpn/outbox.json
docker restart -t 1 "$broker" "$b"
retry queued
docker start "$a"
delivered(){ api "$a" messages | jq -e --arg b "$b" 'any(.[]; .source_node==$b and .metadata.text=="pilot-buffer")' >/dev/null; }
retry delivered
echo 'Recovered queued telemetry after restart'
retry paired
api "$a" fleet/vpn/pause -X POST | jq -e .paused
node=$(api "$b" fleet | jq -er .vpn.node_id)
managed "$a" "{\"action\":\"revoke\",\"node\":\"$node\"}" | jq -e .accepted
hscli nodes list -o json | jq -e 'length==1'
echo 'Revocation passed'

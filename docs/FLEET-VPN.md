# Pair remote receivers in Fleet

Choose **Fleet → Pair a device**. LAN pairing stays available on devices that have never enrolled. Enrolling disables LAN polling and LAN forwarding on that device. Existing records stay visible. Pair an existing receiver again to upgrade its record in place.

Use a dedicated Headscale or Tailscale network. Allow the primary to reach secondaries on TCP 9443 only. Deny lateral traffic between secondaries. Keep the web UI and port 8080 off the internet. Provide outbound coordinator and DERP access at both sites. This release uses VPN IPv4 addresses in 100.64.0.0/10. No incoming public port is needed.

## Set up the primary once

Use SSH or a local console. Create a single-use, non-ephemeral enrollment key at the coordinator. Enter it at the hidden prompt. For hosted Tailscale omit the URL. For Headscale use your own HTTPS address.

```sh
sudo docker exec -it airwaves-manager fleet-enroll self https://headscale.example.org
sudo docker restart airwaves-manager
```

Wait for Fleet VPN to show Connected. Approve the node at the coordinator if required. The primary initiates all Fleet connections. Secondaries cannot add peers or promote themselves if the primary goes offline.

## Invite another device

Create a new single-use key for the secondary. Give it an expiry of 15 minutes or less. Run this command on the primary and paste the key at the prompt.

```sh
sudo docker exec -it airwaves-manager fleet-enroll invite
```

Transfer the entire AW1 invitation privately to the secondary. It contains the one-time key, coordinator, primary ID and a random claim. It is encoded, not encrypted. Treat it as a password. Only accept an invitation from a primary you trust. The automatic pairing window lasts 15 minutes. The coordinator controls expiry of the underlying key separately.

```sh
sudo docker exec -it airwaves-manager fleet-enroll join
sudo docker restart airwaves-manager
```

Fleet automatically verifies the secondary's claim and uses the same pairing handler as manual pairing. Allow a minute for Fleet to refresh. For manual enrollment, substitute the primary VPN node ID for `self` in the first command on the secondary, using a fresh key. Select the secondary by VPN node ID in the primary's Pair dialog. Confirm the ID against the secondary's Fleet page. Discovery lists visible VPN nodes, including unrelated devices.

## Share messages

A secondary shares system info, health and message statistics with its designated primary. On the secondary choose **Fleet → Data forwarding** for all or selected local decoder events. Forwarding starts disabled. The primary fetches batches and acknowledges the last event after ingestion. The queue holds up to 1,000 events in memory. Long outages or restarts can lose events, and interruption before acknowledgment can repeat a batch. This is for live monitoring. Other feeder outputs keep their existing destinations.

## Access and recovery

- **Pause sharing** persists locally. On a primary this suspends polling, invitation acceptance and ingestion. On a secondary it blocks Fleet requests. Resume on the device.
- A linked primary with optional Airframes remote control enabled accepts an owner relay request with method POST and path `/api/v1/fleet/vpn/pause`. The relay cannot resume or pair devices. A signed-out or never-linked device uses the same local enforcement. No account tokens become VPN keys.
- **Unpair** removes the peer and requests a pause on the secondary. If unreachable, pause it locally. To permanently revoke network access remove the node or its grant at the coordinator. A new identity cannot silently replace a pinned peer.
- VPN state, enrollment files and role live in /etc/airwaves/fleet-vpn, excluded from backup and restore. Never clone these files. A successful registration removes the one-time key. Check the manager log and coordinator approval if enrollment fails. To renew an expired key write a new one to the root-only auth-key file in this directory and restart the manager.
- To transfer roles or coordinators, revoke old registrations first. Remove pending keys and disable old LAN forwarding. Stop the manager, securely remove the old fleet-vpn directory and restart for fresh enrollment. Removing this directory restores LAN mode for unpinned peers. Pinned peers never retry over the LAN.

## Verification

Run `bash containers/airwaves-manager/tests/fleet.sh` on a disposable Linux runner with a locally built manager image tagged `fleet-test`. The test creates two private Docker networks, a temporary Headscale coordinator and a local relay. It uses synthetic telemetry and no production accounts.

## Managed pairing pilot

This is a disposable, single-fleet lab. It is disabled on normal installations.
Run the following from the repository root with Docker, Bash, jq and OpenSSL.

```sh
docker build -t aw-fleet-pilot:dev containers/fleet-coordinator
docker build -t aw-fleet-manager:dev containers/airwaves-manager
bash containers/fleet-coordinator/pilot.sh
```

The harness creates two private networks, a mock Docker endpoint, an isolated
Headscale database and a TLS enrollment service. It publishes no ports and
removes test credentials, volumes and networks on exit. Never share its
administrative socket or use the test certificates outside the lab.

The manager reads its role, broker origin, coordinator origin, role credential,
local approval secret and optional private CA path from a read-only
`/run/secrets/fleet.json` mount. The harness generates fresh values. In a
provisioned pilot use the local Control app over HTTPS. In **Fleet → Pair a
device**, approve the primary, create a code and enter it on the secondary
with that device’s own approval secret. The QR contains the same code. A new
code replaces the old one. Codes last five minutes and are consumed on use.
No coordinator enrollment key goes to the browser. Sharing messages remains
a separate choice. Revoke a managed receiver before removing its Fleet entry.

The lab assumes a fresh Headscale database with primary user 1 and secondary
user 2. Its policy grants only primary-to-secondary TCP 9443. Provision
separate coordinator instances for separate labs. Do not expose this pilot as
a public service. Production needs authenticated device provisioning, durable
coordinator state and recovery, tenant separation, quotas, key rotation and a
trusted HTTPS path to the device. A lost initial enrollment response currently
requires operator recovery. Never reset an issuance receipt on a live fleet.

## Optional restart recovery

On a secondary with message forwarding enabled, opt in to saving undelivered
events. Every 30 seconds the receiver attempts to checkpoint the current
queue to a mode-0600 file inside the backup-excluded Fleet directory. The
file is unencrypted. Use only on devices where local storage of decoded
messages is acceptable. Up to 1,000 events fit in memory. Snapshots above
8 MiB are skipped. A restart can replay recently acknowledged events or lose
events since the last snapshot. Restore requires the same primary identity
and reapplies decoder selection. Pausing or changing sharing clears the queue.

### Provision a private pilot fleet

Run the operator tool on a trusted Linux or macOS host. Pick a new directory
outside the repository. Use one directory per isolated coordinator. In this
example, replace both test origins with the HTTPS origins for your lab.

```sh
tool=containers/fleet-coordinator/provision.py
fleet="$HOME/.airwaves-lab"
python3 "$tool" "$fleet" init base --broker https://broker.test:8443 --server https://coord.test
python3 "$tool" "$fleet" add north
python3 "$tool" "$fleet" add south
```

The operator keeps the entire directory private. Each receiver gets only its
own `devices/NAME/fleet.json` mounted read-only at `/run/secrets/fleet.json`.
Give the operator of that receiver its approval secret privately. Keep the
device file out of source control, logs and backups. If the broker uses a
private CA, pass `--ca /broker.pem` to init and mount the public CA certificate
at that path inside each receiver.

Put the broker’s TLS certificate and key in `pilot/cert.pem` and
`pilot/key.pem`. Mount only the `pilot` directory at `/run/pilot` read-only.
Mount the directory as a whole so the broker sees atomic replacements of
`credentials.json`. The registry contains role assignments and token hashes.
Persist the broker’s separate `/data` volume across restarts.

To withdraw the north receiver’s ability to join, run
`python3 "$tool" "$fleet" disable north`. The next enrollment request will
be refused. Current connections remain active and already issued Headscale
keys can remain valid until expiration. For a lost receiver, also revoke its
VPN node from the primary and invalidate outstanding keys at Headscale.
The original device file stays in place to avoid overwriting credentials.
Use a fresh operator label for a replacement.

For an earlier disposable pilot with shared credentials, start a fresh lab
and provision every receiver separately. The new broker refuses to start
without its registry. Existing self-managed Tailscale and Headscale setups
need no changes.

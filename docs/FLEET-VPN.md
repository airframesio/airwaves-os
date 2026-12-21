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

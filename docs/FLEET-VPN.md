# Fleet VPN pilot

Use a dedicated Headscale network or a Tailscale network with device access rules.
Allow the primary to reach its secondaries on TCP 9443 only. Deny lateral access
between secondaries. Keep the management UI and port 8080 off the internet.
Provide outbound coordinator and DERP connectivity at both sites. This pilot
requires IPv4 addresses in 100.64.0.0/10. No inbound port forwarding is needed.

## Enroll once per device

Install the manager and control builds containing this feature. Create one
short-lived, single-use, non-ephemeral enrollment key for each device in the
coordinator. Use the local console or SSH. The prompt hides the key. Omit the
server argument for the hosted Tailscale service.

On the primary, run

```sh
sudo docker exec -it airwaves-manager fleet-enroll self https://headscale.example.org
sudo docker restart airwaves-manager
```

Copy the primary's VPN node ID from Fleet. On each secondary, replace
PRIMARY_NODE_ID with that ID and run

```sh
sudo docker exec -it airwaves-manager fleet-enroll PRIMARY_NODE_ID https://headscale.example.org
sudo docker restart airwaves-manager
```

On the primary, open Fleet → Pair a device. Match the ID on the secondary's
Fleet page before selecting Pair. Discovery lists visible VPN identities,
including non-Airwaves nodes. Pairing requires a successful system info request.
An old LAN peer stays offline until paired again. A pinned peer cannot be
replaced with a different VPN identity without unpairing first.

## Trust and recovery

The primary initiates polling. The secondary accepts only its locally designated
primary, using the original IPv4 address from Tailscale Serve's PROXY header
and the current VPN network map. Only info, overview and message statistics are
available to that primary. No automatic promotion takes place if it goes offline.
Pairing records a polling preference on the primary. **Unpair stops polling but
does not revoke access.** Revoke the device or its grant in the coordinator to
cut off access and restart the secondary to close existing connections.

The manager stores VPN state and role under /etc/airwaves/fleet-vpn, excluded
from Airwaves backups and independent of Airframes sign-in. The enrollment key
is removed after successful registration. On failure, check the server address
and key, device approval, and coordinator policy. To replace an expired key,
supply a fresh one on the same device using a root-only auth-key file in that
directory and restart the manager. To change coordinators or transfer the
primary role, revoke old registrations first, stop the manager, securely remove
the old fleet-vpn state on each affected device and re-enroll. Removing the
directory enables legacy LAN mode for unpinned peers. Never clone machine state.

The Connected label reports the local VPN backend and configured identity.
Check the individual peer for actual reachability. Existing web management,
decoder feeds and forwarding settings remain separate. This pilot does not
provide Airframes-hosted enrollment or policy distribution.

## Two-site acceptance test before release

1. Enroll behind separate NATs without an Airframes session. Pair, verify
   overview and rate updates, then restart both managers and check IDs persist.
2. Repeat with direct UDP blocked. Confirm relay use with
   `docker exec airwaves-manager tailscale status` and verify fresh samples.
3. Confirm an unrelated peer cannot read telemetry and the designated primary
   cannot use admin endpoints on 9443. Revoke the grant and verify polling fails.
4. Sign in and out of Airframes. Confirm the same VPN identities and continued
   polling with a valid grant. Stop the VPN and check no LAN retry occurs.

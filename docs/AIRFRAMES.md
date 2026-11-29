# Airframes account (optional)

Airwaves OS works fully without an account: setup, decoders, feeding any
aggregator, updates and local backups never need one, and nothing is sent to
Airframes unless the owner signs in.

Signing in on **Settings → Airframes** (device flow, client `airframes-feeder`)
does three things:

1. Stores xng's ATC feeder sign-in (`<apps>/xng/atc.json`), as before.
2. Links the device to the account: `POST /feeder/device` with the one access
   token the manager sees. The answer's device token (`afd_...`) is kept in
   `/etc/airwaves/device.json` (mode 600), the same file a Desktop network
   install writes. A device that already has one keeps it.
3. Registers the xng station (`POST /feeder/station` with the device token),
   so it is filed under the device.

A linked device then sends `POST /devices/heartbeat` once a minute (health,
SDRs, apps and `feeds`: each configured feed's app and host, never keys) and
reads `GET /devices/self` (device name, the owner's plan and what it allows,
the account's stations) through `GET /api/v1/airframes/device`.

Signing out calls `DELETE /devices/self` and removes `device.json`, which stops
every call to Airframes. Removing the device on the web or in Desktop revokes
the token: the next heartbeat is refused and heartbeats stop. The token stays
in `device.json` until sign-out, so opening the account page still asks
`GET /devices/self` and shows the device as removed. Signing in again replaces
a revoked token.

What a plan allows (`entitlements`) decides which paid features the control
app offers: cloud backups, remote control, analytics history and alerts.
Billing is a link to airframes.io; there are no purchases on the device.

api-server side: `docs/devices.md` in airframesio/api-server.

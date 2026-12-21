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

## Global DNS names

If your router assigns a new IP, you can still open the feeder by name.
Link the feeder to a free or paid Airframes account, then open **Settings →
Global DNS** on the device. Type a name such as `rooftop`, check any combination
of domains or choose **Select all**, and click **Publish names**.

| Domain | Example address |
| --- | --- |
| `d.airwavesos.com` | `http://rooftop.d.airwavesos.com/` |
| `d.adsb.world` | `http://rooftop.d.adsb.world/` |
| `d.skiesabove.us` | `http://rooftop.d.skiesabove.us/` |

Wait for **Active** before opening a link. If the name is taken, try another
name or fewer domains. Use **Save changes** to rename or change domains.
**Turn off global DNS** requests removal of every name for this feeder.
The device hostname and its `.local` name stay the same. Airframes supplies
the domain list. Adding a new domain never opts existing feeders into it.

**Privacy.** The feature starts off. Anyone who looks up a published name
can see its private IPv4 address, so avoid personal details in the name.
Use it only on the feeder's network. On a different network the same address
can belong to an unrelated device. Global DNS opens no ports. For off-site
access, see [Remote control](#remote-control).

**Troubleshooting.** Some networks filter public DNS replies containing
private addresses. Try the feeder's local IP or its `.local` name on the
same network. A DNS change can take a few minutes to reach your browser.
If the feeder stops reporting for 24 hours, Airframes queues removal of
the address and keeps the name reserved. The next successful renewal restores
it. Losing the private route while still online requests withdrawal sooner.
If signing out offline, remove the feeder from your Airframes account to
revoke its link immediately.

**How it works.** Local `GET /api/v1/airframes/dns` returns settings and
publication status. A `PUT` with `{"label":"rooftop","domains":["d.adsb.world"]}`
uses the host's private route. The browser cannot set the target IP.
`DELETE` switches DNS off. These operations are blocked through the remote
relay. The manager checks for route changes after each successful heartbeat
and renews every ten minutes while enabled. No DNS credentials or preferences
are copied in device backups. See `api-server/docs/devices.md` for setup.

## Backups

Anyone can download a local backup file from the control app (no account).
Linked devices on a plan with backups also keep cloud backups on Airframes.

A backup (`.awb`) is one `tar` archive, compressed with zstd level 19 and
long-distance matching (64 MiB window), then encrypted with
[age](https://age-encryption.org). It holds:

- `manifest.json`: hostname, OS and manager versions, board, installed apps,
  file counts and size.
- `config/`: everything under `/etc/airwaves` except the device link
  (`device.json`), `netinstall.json`, the backup passphrase, generated nginx
  files, and cache, recording and temporary folders.
- `host/`: Wi-Fi and other NetworkManager connections, SSH host keys,
  `authorized_keys` for root and users, the time zone.
- `logs/`: the system journal and the logs of `airwaves*` containers for the
  last days the plan allows (at most 64 MiB each before compression).

Encryption:

- **Local files** are always encrypted with a passphrase the owner types (at
  least 10 characters).
- **Cloud backups** are encrypted by default to the account's backup key. Its
  private half is kept by Airframes, wrapped with a server key, and given only
  to a device linked to the same account while it restores. That makes a
  restore onto new hardware one click.
- Owners who want Airframes unable to read their backups choose
  **passphrase only**. The passphrase is kept on the device
  (`/etc/airwaves/backup-passphrase`, mode 600) for scheduled backups, and is
  needed again to restore on other hardware.

Cloud backups run once a day at a random time between 01:00 and 05:00 local
time (the owner can turn this off), before every Airwaves OS update (at most
five minutes, then the update goes ahead), and on demand. A backup identical
to the newest one is not stored again. The API decides limits by plan and
prunes the oldest backups after an upload, always keeping the newest backup
taken before an update.

Restoring stages the archive first and shows what it holds. Confirm that
the station identity and feeds may resume here. Turn off duplicate senders
on the old receiver first. Applying the preview
writes a safety backup of the current settings to
`/etc/airwaves/backups/before-restore-v2.awb`, copies the settings and host
files, reloads NetworkManager, removes apps the backup did not have and
reinstalls the recorded apps at their recorded image tags.

The manager stops before applying any changes if it cannot save the safety
copy. Preview the previous settings with `POST /restore/previous` under
the backups API. Applying a preview requires its token and
`confirm_station: true`. The undo archive is replaced at the next restore.
Its local key stays under `backups/` and is excluded from exported archives.
The old `before-restore.awb` is left untouched. During repair of a missing
or broken config, the manager preserves a separate `before-repair.awb`
for manual recovery without replacing a working undo point.
Keep an independent backup for a failed disk or replacement hardware.

Manager routes, under `/api/v1/backups`:

| Route | |
| --- | --- |
| `GET /` | settings, current job, cloud list and usage when linked |
| `PUT /settings` | `{ encryption: account\|passphrase, passphrase?, schedule }` |
| `POST /cloud` | start a cloud backup |
| `DELETE /cloud/{id}` | remove a cloud backup |
| `POST /local` | `{ passphrase, log_days? }`, answers the file |
| `POST /restore/local` | body: the file, passphrase in `X-Backup-Passphrase` |
| `POST /restore/cloud/{id}` | `{ passphrase? }` |
| `POST /restore/apply` | `{ token }` from the preview |
| `DELETE /restore` | discard the staged restore |

The gateway accepts uploads up to 1.1 GB on `/api/v1/backups/` and streams
them to the manager.

## Remote control

Optional, off by default, and only for a linked device whose owner's plan
includes it (Pro and Business). Turn it on in the control app under Account,
"Allow remote control from my Airframes account". The manager then keeps one
outbound WebSocket to `$AIRFRAMES_API/devices/connect`, signed in with the
device token, and the owner can use the device from app.airframes.io,
Desktop and Mobile: status, apps, feeds, settings, restarting an app,
rebooting, updates and backups. Nothing listens for inbound connections, so
no port forwarding is needed.

- The switch is stored in `/etc/airwaves/remote.json`, changes only at the
  device (never through the relay) and is left out of backups, so a restore
  never turns it on.
- The relay never runs: this switch, the web terminal, turning SSH on,
  sign-in and sign-out, pairing fleet nodes, install to disk
  (`src/remote.rs` `blocked`). Airframes refuses the same list.
- Relayed requests carry `x-airwaves-remote`. A middleware in front of every
  route (`remote::guard`) refuses them when the switch is off or the path is
  on that list, so a request already on its way when the switch is turned off
  never runs.
- While a remote session is active (a request in the last 2 minutes) the
  control app shows a banner with who is connected and from which app, and
  the Account page lists the last 20 remote changes. Airframes keeps a full
  audit log the owner can read.
- Turning it off, signing out or unlinking the device hangs up at once.

Routes: `GET /api/v1/remote` (`enabled`, `linked`, `connected`, `error`
(`plan`, `unauthorized`, `unreachable`), `session`, `recent`) and
`PUT /api/v1/remote { enabled }`. The WebSocket event `RemoteSession` fires on
each relayed request. Protocol: api-server `src/devices/remote/remote-protocol.ts`.

## Device analytics

On a plan whose `entitlements.analytics.historyDays` is above 0 (Feeder Pro 30
days, Pro 1 year, Business 2 years), a linked device sends 5-minute stats to
`POST /devices/self/stats` (`src/device_analytics.rs`): decoded messages
(total, by decoder app and by message type), average signal level by decoder,
CPU, memory, load and temperature (average and peak), disk use, SDRs seen and
apps running (the lowest in the 5 minutes) and app container exits. It never
sends aircraft, vessels, positions, message text or other aggregators' feeds.
The owner sees the history in the web app and Desktop/Mobile.

The manager samples every 30 seconds and sends each bucket when it closes.
Buckets it could not send wait in memory (two days at most) and go with the
next send; Airframes skips buckets it already has. Nothing is sampled or kept
when the device is not linked, the plan has no analytics (asked again every
hour after a refusal) or the owner turned it off:

| Route | What |
| --- | --- |
| `GET /api/v1/analytics/status` | `{ linked, available, history_days, upload, queued, last_sent_at, last_error, sent }` |
| `PUT /api/v1/analytics/settings` `{ upload }` | On by default for linked devices on such plans; stored in `preferences.device_analytics` |
| `GET /api/v1/analytics/preview` | The running bucket as it would be sent |

The local 24-hour activity chart (`GET /api/v1/messages/stats`) works without
an account, as before.

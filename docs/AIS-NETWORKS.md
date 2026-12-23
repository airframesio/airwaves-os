# AIS networks

Airwaves OS can share the ships its AIS receiver hears with 22 ship tracking
networks at once. One app does it, the **AIS Networks Feeder** (catalog id
`ais-networks`): the AIS-catcher image with no radio, fed by another app.

## How it works

```
xng (a radio on AIS)  ──┐
AIS-catcher app       ──┼─ NMEA over TCP, port 10110 ─▶ AIS Networks Feeder ─▶ each network
receiver on your LAN  ──┘                                (one output per network)
```

- **Source.** The feeder `requires` the `nmea` source kind (AIVDM text over
  TCP). xng serves it on port 10110 of the app network whenever one of its
  radios is on AIS (the manager adds `nmea-tcp` to xng's station file and
  re-applies xng once if an older file lacks it). The AIS-catcher app serves
  it with `-S 10110`. A receiver elsewhere on the network that serves NMEA
  over TCP can be typed in. The port is never published on your network.
- **Networks.** Each network the person picks gets its own output, the way
  that network takes data: NMEA over UDP to the port it hands out, an HTTP
  upload with a station name and key, or AIS-catcher's community hub
  (aiscatcher.org). The registry is `containers/airwaves-manager/data/ais-networks.json`.
- **Settings file.** The manager writes the feeder's AIS-catcher config
  (`ais-networks.json`, mode 0600) into the app's directory, mounted
  read-only at `/config`, before the container is created, and puts the old
  file back if Docker fails. Keys stay in that file and in the recorded
  settings (masked by the config API and in logs); none of the manager's
  settings reach the container's environment. A container re-created from
  the catalog alone still finds its file; reconcile writes it again if it is
  gone (after a restore).
- **Settings.** `AIRWAVES_AIS_NETWORKS` lists the networks by id. What the
  person enters for each is recorded as `AIS_<ID>_<FIELD>`:
  `AIS_MARINETRAFFIC_PORT`, `AIS_GANGWAY_HOST`, `AIS_AIRFRAMES_STATION`,
  `AIS_APRSFI_CALLSIGN`, and `AIS_<ID>_KEY` for keys and passwords (secret).
  Settings of a network turned off are kept, so turning it back on finds them.
- **Airframes.** xng feeds Airframes itself (Feed Airframes page). The feeder
  refuses Airframes when its source is xng, so Airframes doesn't get every
  message twice; with the AIS-catcher app or a LAN receiver as the source it
  uploads to `http://feed.airframes.io:5599` as `<station>-AIS`.

## Stats

`GET /api/v1/ais-networks` lists every network with `enabled`, `status`
(`off`, `stopped`, `starting`, `connected`, `disconnected`, `sending`,
`waiting` or `unknown`), `status_text`, `sent_bytes_per_s`,
`messages_per_min`, `saved` (which settings are saved; secrets by name only),
`details`, `identity` (keys masked), `links`, `uptime_24h`, 48 half-hour
`history` buckets and `problems`, plus the relay (`source` reachability,
messages received per minute, vessels, data sent) and totals. It mirrors
`GET /api/v1/adsb-networks`, so the control app can share components. The
control app shows it on the AIS tab of Feeds (`/feeds/ais`), next to the
ADS-B tab, where the networks are picked too.

The numbers come from the feeder's own web server (app network only):
`/api/output_stats.json` gives each output's counters under its network id
(the hub is "Community Feed"), `/api/stat.json` what it received. The hub
holds a connection (connected or not); HTTP networks report each upload as
a connect that worked or failed; UDP networks never answer, so "sending"
(bytes leaving while ships are heard) is all there is. A sampler reads it
once a minute and keeps 24 hours in memory (`src/ais_stats.rs`, using
`src/feeder_stats.rs`).

## Networks

| Network | How it takes data | Account | You enter |
|---|---|---|---|
| Airframes (`airframes`) | HTTP upload to feed.airframes.io:5599 | Optional | station id |
| aiscatcher.org (`aiscatcher`) | AIS-catcher community hub | Optional | - |
| MarineTraffic (`marinetraffic`) | UDP to 5.9.207.224:your port | Yes | port |
| VesselFinder (`vesselfinder`) | UDP to ais.vesselfinder.com:your port | Yes | port |
| AISHub (`aishub`) | UDP to data.aishub.net:your port | Yes | port |
| MyShipTracking (`myshiptracking`) | UDP to 178.162.215.175:your port | Yes | port |
| ShipXplorer (`shipxplorer`) | UDP to hub.shipxplorer.com:your port | Yes | port |
| ShipFinder (`shipfinder`) | UDP to ais.shipfinder.co.uk:4001 | No | - |
| BoatBeacon (`boatbeacon`) | UDP to boatbeaconapp.com:5322 | No | - |
| HPRadar (`hpradar`) | UDP to aisfeed.hpradar.com:your port | Yes | port |
| aprs.fi (`aprsfi`) | HTTP upload to aprs.fi | Yes | callsign, ais password |
| vesseltracker (`vesseltracker`) | UDP to 83.220.137.136:your port | Yes | port |
| ShippingExplorer (`shippingexplorer`) | UDP to 144.76.54.111:your port | Yes | port |
| AISFriends (`aisfriends`) | UDP to ais.aisfriends.com:your port | Yes | port |
| MLAT UK (`mlat-uk`) | UDP to feed.mlat.uk:50001 | No | - |
| OpenWaters (`openwaters`) | UDP to udp.ais.openwaters.io:10110 | No | - |
| ADSB Italia (`adsbitalia`) | UDP to feed.adsbitalia.it:10110 | No | - |
| AISTrail (`aistrail`) | HTTP upload to api.aistrail.com | Yes | station name, station key |
| Gangway (`gangway`) | UDP to your address:your port | Yes | address, port |
| AIS Fleet (`aisfleet`) | UDP to your address:your port | Yes | address, port |
| OARC AIS (`oarc`) | UDP to ais.oarc.uk:your port | Yes | port |
| Chaos Consulting AIS (`chaos-consulting`) | HTTP upload to ais.chaos-consulting.de | Yes | station, password |

Fields marked optional on the AIS tab of Feeds: aiscatcher.org's sharing
key (without one the station shares anonymously, with no station page) and
MarineTraffic's address (only if it gave you one other than the default).

## Adding a network

1. Add an entry to `data/ais-networks.json`: `output` (`udp` with `host`
   and/or `port`, `http` with `url`, `id`, `userpwd`, `protocol`,
   `interval`, `gzip`, or `hub`), and `fields` for what the person enters
   (`port`, `host`, `key`, `station`, `callsign`). Templates may use
   `{port}`, `{host}`, `{key}`, `{station}` and `{callsign}`; a link
   (`stats_url`, `signup_url`) never carries `{key}`.
2. `cargo test ais_` checks the entry (unique id, https links, fields that
   fill every template, secrets only in `key`).
3. Keep this table in step.

## Outside Airwaves OS

People who run xng or AIS-catcher on their own feed the same networks
directly; see "Share AIS with other networks" on docs.airframes.io
(`docs/feeding/modes/ais.md`).

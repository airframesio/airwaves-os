# AGENTS.md

Instructions for anyone (people and coding agents) changing Airwaves OS. The
rest of the repository guide is in [CLAUDE.md](CLAUDE.md).

## Switching between Claude and Grok

The chat does not follow you to the other agent. In-progress work lives
in `.agent-handoff/CURRENT.md` on this branch. When that file exists,
read it before editing code and continue from its Next section. Do not
redo Done. Delete `.agent-handoff/CURRENT.md` in the commit that finishes
the handed-off task so future sessions do not resume stale work.

Before Claude usage runs out, or when you should stop so the other agent
can take over, follow [docs/AGENT-HANDOFF.md](docs/AGENT-HANDOFF.md).
In Claude Code, `/aw-handoff` writes the handoff. Commit it on the current
`feature/`, `fix/`, `chore/`, or `docs/` branch, never `claude/`.
Grok Build reads the same file and writes it back the same way.

## Release channels: dev, then beta, then stable

Devices follow one of three channels, each a manifest in `releases/`
(`dev.json`, `beta.json`, `stable.json`). The rule:

- **Every change flows dev -> beta -> stable.** A feature or fix lands on
  `main` (dev) first, then goes to beta, then to stable.
- **Never ship to stable only.** Stable is never ahead of beta or dev. If
  something has to reach stable quickly (a hotfix), it also goes into beta and
  dev in the same change.
- **dev has everything in beta, and beta has everything in stable.** In
  version terms: stable <= beta <= dev, always.

How this is enforced:

- `scripts/channels.py check` fails when beta or dev is behind stable, or dev
  is behind beta. The **Channel Order** workflow runs it on every pull request
  and push that touches `releases/`.
- `scripts/channels.py sync` moves beta and dev forward to stable (and dev to
  beta) wherever they are behind, by copying the newer manifest. It never
  moves a channel backward.
- `scripts/pin-manifest.py stable vX ...` runs `sync` after pinning stable, so
  a stable release always updates `beta.json` and `dev.json` too. Commit all
  three manifests in the same pull request.
- CI's `pin-manifest` job (Build Containers) pins dev/beta to the image just
  built only when that is a step forward (`scripts/channels.py can-pin`). An
  older run that finishes late, or a dev build of a version stable already
  released, leaves the channel alone. Bump the manager `Cargo.toml` and the
  control `package.json` to the next version right after a release so dev
  builds outrank stable again.

Releases:

- One release at a time; other work rides along in the next one.
- A stable release: bump the manager `Cargo.toml` and control `package.json`,
  tag `vX` in BOTH airwaves-os and airwaves-os-control (the gateway clones the
  control app at that tag), wait for Build Containers "Verify both images",
  then pin `releases/stable.json` with `scripts/pin-manifest.py ... --archive`
  (which also brings beta and dev up to X). Full steps: `docs/UPDATES.md`.
- Every release gets a plain-language entry in `releases/notes.json` (shown on
  the Updates page; pin-manifest and Channel Order refuse a stable or beta
  version without one). See `docs/UPDATES.md`, "Release notes".
- Tags and manifest pushes to `main` need Kevin's go-ahead.

Airplanes.live feeder (`src/airplaneslive.rs`, catalog id `airplanes-live`):
the Ultrafeeder image with no radio, fed Beast by another app like
Plane.Watch (`requires` beast). Installs and re-applies make the feeder UUID
once and build `ULTRAFEEDER_CONFIG` from `ENABLE_MLAT`;
`GET /api/v1/apps/airplanes-live/status` adds what
`api.airplanes.live/feed-status` sees for the device's public address. No
control app page yet.

ADS-B networks (`src/adsb_networks.rs`, `data/adsb-networks.json`; docs/ADSB-NETWORKS.md):
49 networks in one registry. Beast-only networks are fed by one app, the
ADS-B Networks Feeder (catalog id `adsb-networks`, Ultrafeeder with no radio):
`AIRWAVES_NETWORKS`, `AIRWAVES_MLAT_NETWORKS` and `AIRWAVES_FEEDER_IDS`
become `ULTRAFEEDER_CONFIG` on every install and re-apply (`prepare`), with a
feeder UUID per network kept while it is off. AussieADSB assigns each station
a key and a Beast port when it registers (`src/aussieadsb.rs`, from the setup
dialog; key in the secret `AUSSIEADSB_KEY`, port in `AIRWAVES_FEED_PORTS`). UAT
(978 MHz) is an optional second source from dump978 or xng 0.48+ (`AIRWAVES_UAT_HOST`,
`uat_in`; FlightAware and AirNav use `UAT_RECEIVER_HOST`), declared in the
catalog's `optional_inputs`. Networks with their own client
(Flightradar24, FlightAware, Plane Finder, AirNav Radar, OpenSky, ADSBHub,
RadarVirtuel, 1090MHz UK, sdrmap, Plane.Watch, Airplanes.live) have catalog
apps whose keys `prepare` checks. ADSBHub reads SBS (`requires` kind `sbs`;
xng older than 0.48 serves SBS only while ADS-B is its only mode; `mode-s-only`
lifts that). No decoder is favored as a source: `app_sources.rs` lists every
catalog app that `provides` the kind, ready ones first, then by name. `src/adsb_stats.rs` samples
every feeder each minute (readsb stats.prom and mlat-client files in the
feeder, each client's status file or log, adsb.lol/adsb.fi feed checks) for
`GET /api/v1/adsb-networks` (status, MLAT, 24 h uptime, feeder IDs, links;
keys never shown whole) and records AirNav/OpenSky IDs the clients make.
`src/feeder_stats.rs` holds the parts other network lists reuse. Control app:
Feeds, ADS-B networks tab (`/feeds/adsb`).

AIS networks (`src/ais_networks.rs`, `data/ais-networks.json`; docs/AIS-NETWORKS.md):
22 ship tracking networks, all fed by one app, the AIS Networks Feeder
(catalog id `ais-networks`, AIS-catcher with no radio), which reads NMEA over
TCP (`requires` kind `nmea`, port 10110: xng while a radio is on AIS, the
AIS-catcher app with `-S 10110`, or a LAN receiver). `AIRWAVES_AIS_NETWORKS`
plus `AIS_<ID>_<FIELD>` settings (ports, hosts, station names; `_KEY` is
secret) become AIS-catcher's own config file `ais-networks.json` in the app
directory (0600, mounted read-only, commit/rollback like auto_rx; written again
by reconcile), so keys stay out of the container env. Airframes is refused when
the source is xng (xng feeds it natively). `src/ais_stats.rs` reads the
feeder's `/api/output_stats.json` (outputs labelled by network id) each minute
for `GET /api/v1/ais-networks` (same row shape as ADS-B; keys never shown).
Control app: the AIS tab of Feeds (`/feeds/ais`).

Datalink networks (`src/datalink_networks.rs`, `data/datalink-networks.json`;
docs/DATALINK-NETWORKS.md): networks besides Airframes that take ACARS, VDL2
and HFDL (ADSB Italia). `XNG_DATALINK_NETWORKS` on xng makes the manager write
`[outputs.airframes.<mode>] targets` (Airframes' ingest, then each network);
with Feed Airframes off only the networks, `transport = "ports"` and
`XNG_STATION_SYNC=off`. `GET /api/v1/datalink-networks` reads the station
file back. acarsdec, dumpvdl2, dumphfdl and ACARS Router supply the same
networks through the manager (`src/datalink_feed.rs`, ZeroMQ reader
`src/zmq_sub.rs`): picks in `preferences.datalink_feeds`, set by
`PUT /api/v1/datalink-networks/{id}/decoders`. No decoder is favored.
Control app: Feeds overview.

## App catalog

How to write a catalog entry, native screens (`control_page`), the app's own
web UI (`web_app`) and catalog screenshots: [docs/APP-SDK.md](docs/APP-SDK.md).

## Conventions

- Branch names start with `feature/`, `fix/`, `chore/` or `docs/`, never
  `claude/`.
- US English in all user-facing text.

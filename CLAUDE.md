@AGENTS.md

# Airwaves OS

Radio-focused operating system based on Armbian. Tagline: "Radio software that just works."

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

## Architecture

```
Host OS (Armbian minimal, BUILD_MINIMAL=yes)
├── Kernel + systemd + Docker
├── systemd-networkd + avahi (mDNS: airwaves-XXXXXX.local)
├── SDR udev rules (RTL-SDR, Airspy, HackRF, SDRplay, Funcube)
└── Docker containers
    ├── airwaves-gateway  (nginx, port 80, serves control app, proxies /api/ + /ws/)
    ├── airwaves-manager  (Rust/axum, port 8080, 24 REST endpoints + WebSocket)
    └── [decoder/feeder apps from catalog]
```

## Repository Structure

```
armbian/
  build.sh                     # Clones armbian/build at pinned tag, runs compile
  userpatches/
    common-airwaves.conf       # Core build config (BUILD_MINIMAL=yes, VENDOR=Airwaves_OS)
    config-airwaves.conf       # Board-specific overrides
    targets.yaml               # Tier 1 boards: RPi 4B/5, Rock 5B, OPi5, x86 UEFI
    extensions/
      airwaves-base.sh         # Users, MOTD, config dirs, init service
      airwaves-docker.sh       # Docker CE, compose, container lifecycle
      airwaves-networking.sh   # systemd-networkd, avahi/mDNS
      airwaves-hardware.sh     # SDR udev rules, kernel module blacklist
      airwaves-os/             # Extension data: config files, scripts, templates
containers/
  airwaves-gateway/            # Nginx reverse proxy + control app static files
  airwaves-manager/            # Rust API (axum + bollard + sysinfo + reqwest)
catalog/                       # App catalog definitions
releases/                      # Release manifests
```

## Manager API (containers/airwaves-manager)

Rust project with hexagonal architecture:
- `src/domain/` - Data models (ContainerInfo, SystemInfo, SdrDevice, FeedConfig, etc.)
- `src/ports/` - Trait interfaces (DockerPort, SystemPort, HardwarePort, ConfigPort)
- `src/adapters/` - Implementations (DockerAdapter via bollard, SystemAdapter via sysinfo)
- `src/handlers/` - HTTP handlers (system, containers, hardware, network, config, apps, feeds, tracking, fleet, exec)
- `src/ws/` - WebSocket event types
- `src/main.rs` - Router, state, background tasks (stats broadcaster, Docker event watcher)

24 endpoints total. Config stored at `/etc/airwaves/config.json`. Catalog at `/etc/airwaves/catalog.json`.

Known SDR models (USB ids, identifying strings, sample rates, usable capture
width, tuning range, USB traffic) are in `containers/airwaves-manager/data/sdr-models.json`,
read by `src/sdr_models.rs` and served at `GET /api/v1/hardware/sdr/models`.
Every SDR in the lists carries its `model`; xng radios carry `capture`
(`usable_mhz` = 80% of the planned rate). USB can't tell an Airspy R2 from a Mini, so
`src/airspy_probe.rs` asks each Airspy for its sample rates (vendor request 25,
works while xng streams; R2 10/2.5 MS/s, Mini 6/3). A user pick
(`PUT /hardware/sdr/{id}/model`, kept by serial in `hardware.sdr_models`) wins;
with no answer an Airspy is a Mini unless its name says Airspy R2. Anything that packs channels onto radios uses it; the
control app's `lib/sdrCapabilities.ts` only holds the per-type fallbacks.

Each model's `controls` (bias tee, gain stages by SoapySDR name, filters,
antenna ports, notches) drive the Radios page settings. `src/radio_settings.rs`
keeps a radio's choices in `hardware.sdr_settings` (by serial, like model
picks; `PUT /hardware/sdr/{id}/settings`, `GET /hardware/sdr/settings`),
checks them against the model and appends them to the radio's xng `sdr`
string (`bias=1,bandwidth=6M,gain.IFGR=40,antenna=Antenna B,set.rfnotch_ctrl=true`;
`bandwidth=` only for xng 0.40+). A frequency converter in front of a radio
(`offset_mhz`, SpyVerter 120 / Ham It Up 125, negative for a downconverter)
is kept for any model, becomes `offset=120M` (xng 0.38+, native Airspy 0.41+)
and shifts the radio's tuning range for the mode planner. A frequency
correction (`ppm`, up to 200 either way) is kept for any model but the Airspy
HF+ and becomes `ppm=N` where the xng image applies it (SoapySDR radios
always, HackRF 0.43+, Airspy R2 / Mini 0.44+); an older image runs the radio
without it. `XNG_SDR_n` keys are
the manager's records, rewritten on every apply: an offset typed onto one is
moved into the radio's settings (`offsets_from_records`). SDRplay's API can't be shipped: after the
user accepts its license (`PUT /hardware/sdrplay-license`,
`hardware.sdrplay_license_accepted`) xng gets `XNG_SDRPLAY_LICENSE=accept`
and downloads it on the device; until then, or on xng older than 0.40,
SDRplay radios are left out of xng.

SDR diagnostics (`src/sdr_diagnostics.rs`, `GET /api/v1/hardware/sdr/diagnostics`)
joins the radio list, the USB buses and xng's per-radio health (`/api/radios`,
xng 0.32+: overflows, lost samples, decoder CPU, noise floor, signals heard;
`fetch_radio_health()`), and marks radios `over`/`ok`/`under`/`unused` with
suggestions. Bus load = sum of rate x `bytes_per_sample` (live rate from xng,
else RTL 2.4 MS/s / catalog max) against `budget_mbps`. xng restarts come from
`xng_live::restarts`. The control app shows it on the Diagnostics page.

Signal check (`src/signal_check.rs`): `POST /hardware/sdr/{id}/signal-check`
samples a free RTL-SDR with `rtl_sdr` (FM 98, 131 and 1090 MHz, half a second
each) and says "heard" (signals 50 kHz+ wide 10 dB over the floor, or power
bursts) or "quiet"; narrow spurs don't count. Radios xng runs are judged from
xng's own `signal` numbers (`fetch_radio_health`, xng 0.32+, same rule); other
radios in use come back "unavailable".
`GET /hardware/sdr/signal-checks` lists the latest results.

Hardware sensors (`src/sensors.rs`, `GET /api/v1/hardware/sensors`): lm-sensors
on the host (`sensors -j` via nsenter; images 1.0.73+), else the manager image's
own lm-sensors, else `/sys/class/hwmon`, plus `/sys/class/thermal` zones no chip
covers and the Pi firmware's `get_throttled` flags. Each reading gets `ok`/`warn`/
`crit` from the chip's sane limits, else defaults (80/90 °C, drives 60/70; Pi
`cpu_thermal` 80/85, where the firmware throttles). Images run
`airwaves-sensors-setup` once at first boot (x86 only: coretemp, k10temp,
drivetemp and `sensors-detect --auto` drivers into
`/etc/modules-load.d/airwaves-sensors.conf`; ARM uses the device tree);
`POST /hardware/sensors/detect` runs it again (older images: modprobe only).
The control app's Sensors page shows them. Hardware profiling
(`src/profiling.rs`, `SensorPoint`) samples them too and reports a `sensors`
summary (hottest per category, slowest fan, warn/crit share, driver names).

Local military view (`src/military.rs`, `GET /api/v1/military`,
`PUT /api/v1/military/watchlist`): a 10 s sampler over the map's vehicles
keeps military aircraft (xng/readsb military flag, public military ICAO
blocks, a short list of military-only callsigns, the user's watch list in
`preferences.military_watchlist`) and AIS ship type 35, in memory (tracks
6 h, sightings 24 h). Orbits are a port of api-server `src/military/orbits.ts`
(signed turns, full laps within 90 min, laps within 10 min and 40 NM merge,
holding patterns, racetracks by covariance axes) with its spec cases; change
both together. Nothing is fetched
from the internet.

radiosonde_auto_rx (`src/autorx.rs`, catalog id `radiosonde-auto-rx`, GPL:
only its Docker image runs, none of its code is in the manager). Installs and
re-applies write `station.cfg` into the app directory from the `AUTORX_*`
settings (uploads off by default; SondeHub/APRS get the feeder-shared
position; passwords stay out of the container env). A follower polls
`airwaves-radiosonde-auto-rx:5000` (`/get_telemetry_archive`,
`/get_task_list`): sondes go to the Map as `vehicle_type` sonde (source
`radiosonde-auto-rx`, telemetry and `prediction` in `details`), new frames to
Live messages, and `GET /api/v1/apps/radiosonde-auto-rx/status` feeds the
control app's Radiosondes page. Predictions are made on the device (port of
xng's `outputs/sonde/predict.rs`); with SondeHub on, SondeHub's prediction is
fetched and wins. A sonde xng hears too is shown once (`autorx::same_sonde`,
serials without auto_rx's type prefix).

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

- **Naming**: `airwaves` prefix everywhere. Config: `/etc/airwaves/`. Containers: `airwaves-*`.
- **Releases**: Trixie (primary) + Bookworm (legacy) + Noble (RPi boards requiring flash-kernel)
- **Tier 1 boards**: RPi 4B, Rock 5B, Orange Pi 5, x86 UEFI
- **Armbian build tag**: pinned in `armbian/build.sh` (currently v26.2.1)
- **All user software runs in containers** - host OS is minimal

## Release channels

Every change flows dev -> beta -> stable: stable is never ahead of beta or dev,
and anything that reaches stable also goes into beta and dev. Keep
stable <= beta <= dev (`scripts/channels.py check`; `scripts/channels.py sync`
fixes it; `scripts/pin-manifest.py stable ...` runs the sync). Details and the
release steps are in [AGENTS.md](AGENTS.md); keep the two files in sync.
Each release needs a plain-language entry in `releases/notes.json` (Updates
page "What's new"; `docs/UPDATES.md`, "Release notes").

## Development

```bash
# Start the manager locally
make dev-up          # Builds and runs manager container at localhost:8080

# Start the control app (separate repo: airframesio/airwaves-os-control)
cd ../airwaves-os-control && npm run dev   # Vite proxies /api/v1/* to manager

# Check Rust compilation
make check

# Build OS image (requires Linux)
make build-x86       # x86 UEFI
make build-rpi4      # Raspberry Pi 4B
```

## Control App (airframesio/airwaves-os-control)

React + Vite + Wouter + shadcn/ui + TanStack Query. NOT Next.js.
- API client: `client/src/lib/api.ts`
- TanStack Query hooks: `client/src/hooks/useAirwavesApi.ts`
- WebSocket hook: `client/src/hooks/useManagerEvents.ts`
- API detection: `client/src/hooks/useApiStatus.ts`
- All pages fall back to mock data when API unavailable

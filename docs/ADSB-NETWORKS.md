# ADS-B networks

Airwaves OS can share ADS-B with 49 flight tracking networks. Each one is a
choice the owner makes; nothing is shared until they pick it. Airframes does
not take ADS-B: it goes to these partner networks.

The list lives in one file, `containers/airwaves-manager/data/adsb-networks.json`
(read by `src/adsb_networks.rs`). It holds each network's name, website, feed
addresses, MLAT server, whether it needs an account, who runs it (community,
nonprofit, commercial), what it does with the data, and its status, claim and
sign-up pages. The control app's **ADS-B networks** tab in Feeds (`/feeds/adsb`),
the catalog and the route inventory all read it. A test checks that every catalog app that needs
Beast or SBS is in it, and that every network with its own app has a catalog
entry with install notes.

## Two ways a network is fed

**The ADS-B Networks Feeder** (catalog id `adsb-networks`) feeds every network
that takes plain Beast. It is the Ultrafeeder image with no radio and no map:
it reads Beast from readsb, Ultrafeeder, Airspy ADS-B, xng or a receiver on the network
(`BEASTHOST`/`BEASTPORT`) and opens one connection per network, with
mlat-client where the network runs MLAT. The owner picks networks on the
ADS-B networks tab in Feeds; the manager keeps the choice in three settings and builds
`ULTRAFEEDER_CONFIG` from them on every install and re-apply:

| Setting | Holds |
|---|---|
| `AIRWAVES_NETWORKS` | Network ids, comma separated |
| `AIRWAVES_MLAT_NETWORKS` | The ones with MLAT on (a subset) |
| `AIRWAVES_FEEDER_IDS` | `id=FEEDERID;...`, one per network |

The manager makes a random feeder ID (UUID) for each network the first time
it is fed and keeps it, also while the network is turned off, so a network
sees the same station after a re-apply. Skydex and [Yonder](https://theyonderapp.com/feed/adsb/)
issue station IDs. [SkyTrack Insights](https://skytrackinsights.com/contribute)
asks the owner to generate or reuse a UUID, register the receiver and verify
their email. [SAN Network](https://github.com/Sannetworktr/adsb-feeder-guide)
makes a UUID for each ADS-B connection in the owner's account. Paste the
registered ID for each of these four networks. SAN Network's MLAT server takes
TCP only, so its registry entry adds `--no-udp` (`mlat_args`).

[AeroDataBox](https://aerodatabox.com/feed), [Airport-Frequencies.com](https://www.airport-frequencies.com/feed/)
and [ArkSignal](https://arksignal.net/feed/adsb) also accept an existing
receiver UUID. [BharatRadar](https://bharatradar.com/docs/get-started/become-a-feeder/)
needs no account and publishes contributions under [CC0](https://bharatradar.com/privacy-license/).
Where the registry specifies `feeder_id_format: uuid`, use a nonzero UUID
in 8-4-4-4-12 form.

FlightDeck and PlaneTrack support optional IDs (`feeder_id: site_optional`).
FlightDeck Pro
counts a feed only with FlightDeck's ID, and PlaneTrack credits the feed to an
account with its ID. The setup dialog shows the ID in use for these, so the
owner can replace it with the network's; left alone, the made one is used.
Networks that link a station by the ID it sends (AvioADSB, RealTraffic) need
no box: the ID is on the network's card.

AussieADSB gives each station its own key and its own Beast port when it
registers (`feeder_id: registered`, port 0 in the registry). The setup dialog
registers the station from its suburb, postcode, the owner's name and email
(`POST /api/v1/adsb-networks/aussieadsb/register`), or looks up the key of a
station registered before (`POST .../aussieadsb/lookup`). Both require
`consent: true`. Registration sends the four fields above plus the device's
MAC address, OS and client versions, source port and MLAT choice. MLAT
defaults to off unless `mlat: true` is supplied.

AussieADSB uses **unencrypted TCP** at `aussieadsb.com:5000`
(`src/aussieadsb.rs`). An observer on the connection could see registration
details and station keys. Lookup and subsequent background status checks
also send the station key. The station key doubles as the feeder ID and MLAT
name. Local administrators can read it in the device's settings and in the
active Ultrafeeder connector. Airwaves OS masks the key in configuration
responses, backups, app logs and the network overview.

Save `AUSSIEADSB_KEY` with the assigned `AIRWAVES_FEED_PORTS` entry
(`aussieadsb=<port>`). A settings edit can send `__REDACTED__` to reuse the
saved key with its original port. Replacing the key requires the new port in
the same request. The manager migrates old packed IDs to the private setting.
Registration details are not persisted in the device's settings.

For other networks, `MLAT_USER` is the
name shown on MLAT maps (`airwaves-<8 hex>` when left blank). The feeder's
extra ADS-B Exchange stats upload is off, and ADSB Italia's registration is on
only while ADSB Italia is fed. The feeder also serves SBS on port 30003 for
apps that read it.

**Networks with their own client** get a catalog app each: Flightradar24,
FlightAware, Plane Finder, AirNav Radar, OpenSky Network, ADSBHub,
RadarVirtuel, 1090MHz UK, sdrmap, Plane.Watch and Airplanes.live. Each one
asks for its source on install like any app with `requires` (see
[APP-SDK.md](APP-SDK.md) 3a), and the manager checks its key or account
fields before the container is made (`adsb_networks::prepare`): an FR24 key is
16 hex digits, a 1090MHz UK key `0x` and 16 hex digits, RadarVirtuel needs an
email address, and so on. ADSBHub reads SBS, not Beast (`requires` kind `sbs`).

xng older than 0.48 serves SBS only while ADS-B is its only mode, because its SBS output
carries every mode's positions (ADS-C over ACARS included), which an ADS-B
network must not get.

The readsb and Ultrafeeder catalog entries no longer list these networks as
suggested feeds: a network is one pick in the ADS-B Networks Feeder, with its
own feeder ID, MLAT and stats, and a second entry on the decoder would feed
it twice. A test keeps it that way.

Some networks take more than ADS-B. ADSB Italia also takes ACARS, VDL2 and
HFDL (from xng, see [DATALINK-NETWORKS.md](DATALINK-NETWORKS.md)) and AIS
(the AIS Networks Feeder).

## UAT (978 MHz)

In the United States many light aircraft send ADS-B on 978 MHz (UAT) instead
of 1090 MHz. [Most networks take both over one connection](https://sdr-enthusiasts.gitbook.io/ads-b/foundations/deploy-dump978-usa-only),
so UAT is a second, optional source for four feeders:

| App | Settings | Reads |
|---|---|---|
| ADS-B Networks Feeder, Airplanes.live | `AIRWAVES_UAT_HOST`, `AIRWAVES_UAT_PORT` | Raw messages, port 30978 |
| FlightAware | `UAT_RECEIVER_HOST`, `UAT_RECEIVER_PORT` | Raw messages, port 30978 |
| AirNav Radar | `UAT_RECEIVER_HOST`, `UAT_RECEIVER_PORT` | Decoded JSON, port 30979 |

It is off until the owner picks a source: the dump978 app (its own radio), xng
0.48 or newer with a radio on UAT, or a dump978 elsewhere on the network. For the first two the manager puts
`adsb,<host>,<port>,uat_in` in `ULTRAFEEDER_CONFIG`. readsb then converts each
UAT message to its 1090 MHz equivalent and sends it to every network it feeds;
there is no per-network switch, because one readsb serves them all. FIS-B
weather is not sent. The feeder's SBS output carries the UAT aircraft too.

Leave it blank when the ADS-B source already mixes in UAT (an Ultrafeeder with
its own `uat_in`), or those aircraft go out twice. xng 0.48
added `uat-raw`, `uat-json` (dump978's formats and ports) and `mode-s-only`,
which keeps positions from UAT, HFDL and ACARS off its Beast and SBS outputs, so
one xng can supply ADS-B and UAT side by side. An older xng can't be the UAT
source, nor the ADS-B source while it has a radio on UAT or HFDL. Two 1090 MHz
radios on one xng can't feed ADS-B either way, because their clocks would mix.

The catalog declares it in `optional_inputs`
([APP-SDK.md](APP-SDK.md) 3a). `GET /api/v1/adsb-networks` reports the source
in `relay.uat_source`.

## Every network

| Network | Fed by | Beast | MLAT | Account | Operator | Region |
|---|---|---|---|---|---|---|
| [1090MHz UK](https://www.1090mhz.uk) | Own app (`radar1090-uk`) | its client | No | Required | Community | United Kingdom, Ireland and nearby |
| [ADS-B Exchange](https://www.adsbexchange.com) | Feeder | `feed1.adsbexchange.com:30004` | `feed.adsbexchange.com:31090` | None | Commercial | Worldwide |
| [ADSB Italia](https://www.adsbitalia.it) | Feeder | `feed.adsbitalia.it:31108` | `mlat.adsbitalia.it:41113` | None | Community | Italy and nearby |
| [adsb.fi](https://adsb.fi) | Feeder | `feed.adsb.fi:30004` | `feed.adsb.fi:31090` | None | Community | Worldwide |
| [adsb.lol](https://adsb.lol) | Feeder | `feed.adsb.lol:30004` | `feed.adsb.lol:31090` | None | Community | Worldwide |
| [adsb.win](https://adsb.win) | Feeder | `feed.adsb.win:30004` | `mlat.adsb.win:31090` | None | Community | Worldwide |
| [ADSBHub](https://www.adsbhub.org) | Own app (`adsbhub`) | its client | No | Required | Community | Worldwide |
| [ADSBiq](https://www.adsbiq.com) | Feeder | `feed.adsbiq.com:30004` | `feed.adsbiq.com:31090` | None | Community | Worldwide |
| [AeroDataBox](https://aerodatabox.com) | Feeder | `feed.aerodatabox.com:30004` | `feed.aerodatabox.com:31090` | Optional | Commercial | Worldwide |
| [AirNav Radar](https://www.airnavradar.com) | Own app (`airnav-radar`) | its client | Optional (`ENABLE_MLAT`) | Optional | Commercial | Worldwide |
| [Airplanes.live](https://airplanes.live) | Own app (`airplanes-live`) | its client | Optional (`ENABLE_MLAT`) | None | Community | Worldwide |
| [Airport-Frequencies.com](https://www.airport-frequencies.com) | Feeder | `feed.airport-frequencies.com:30004` | `feed.airport-frequencies.com:31090` | Optional | Community | United States, Midwest |
| [ArkSignal](https://arksignal.net) | Feeder | `feed.arksignal.net:30004` | `feed.arksignal.net:31090` | Optional | Community | United States, Arkansas |
| [AVDelphi](https://www.avdelphi.com) | Feeder | `data.avdelphi.com:24999` | No | Optional | Nonprofit | Worldwide |
| [AussieADSB](https://aussieadsb.com) | Feeder (registers the station) | `aussieadsb.com`, port assigned at registration | `aussieadsb.com:30000` | Required | Community | Australia and Oceania |
| [AvioADSB](https://avioadsb.org) | Feeder | `feed.avioadsb.org:30004` | `feed.avioadsb.org:31004` | Optional | Commercial | Worldwide |
| [BharatRadar](https://bharatradar.com) | Feeder | `feed.bharatradar.com:30004` | `feed.bharatradar.com:31090` | None | Community | India |
| [Crosswind](https://crosswind.one) | Feeder | `feed.crosswind.one:30004` | No | Optional | Community | Worldwide |
| [Dataero](https://dataero.eu) | Feeder | `adsb.dataero.eu:30005` | `adsb.dataero.eu:31090` | None | Community | Europe |
| [FlightAware](https://flightaware.com) | Own app (`flightaware`) | its client | Optional (`ALLOW_MLAT`) | Required | Commercial | Worldwide |
| [FlightDeck](https://www.tryflightdeck.com) | Feeder | `feed.tryflightdeck.com:30004` | No | Optional | Commercial | Worldwide |
| [Flightradar24](https://www.flightradar24.com) | Own app (`flightradar24`) | its client | No | Required | Commercial | Worldwide |
| [Fly Italy ADSB](https://flyitalyadsb.com) | Feeder | `dati.flyitalyadsb.com:4905` | `dati.flyitalyadsb.com:30100` | None | Community | Worldwide, strongest in Italy |
| [FlyOverhead](https://flyoverhead.com) | Feeder | `feed.flyoverhead.com:30004` | No | None | Commercial | Worldwide |
| [FRL Radar](https://frlradar.nl) | Feeder | `feed.frlradar.nl:30004` | `feed.frlradar.nl:30100` | None | Community | Netherlands, Friesland |
| [HPRadar](https://hpradar.com) | Feeder | `skyfeed.hpradar.com:30004` | `skyfeed.hpradar.com:31090` | None | Community | Worldwide |
| [Kołuje](https://koluje.pl) | Feeder | `feed.koluje.pl:30004` | No | Optional | Commercial | Europe, strongest in Poland |
| [map.flights](https://map.flights) | Feeder | `feed.map.flights:30004` | `mlat.map.flights:31090` | None | Community | Worldwide |
| [Metar Atlas](https://metaratlas.com) | Feeder | `feed.metaratlas.com:30004` | No | None | Commercial | Worldwide |
| [mlat.uk](https://mlat.uk) | Feeder | `feed.mlat.uk:30004` | `feed.mlat.uk:31090` | None | Community | United Kingdom |
| [OpenSky Network](https://opensky-network.org) | Own app (`opensky-network`) | its client | Optional (`ENABLE_MLAT`) | Required | Nonprofit | Worldwide |
| [Plane Finder](https://planefinder.net) | Own app (`planefinder`) | its client | No | Required | Commercial | Worldwide |
| [Plane.Watch](https://plane.watch) | Own app (`plane-watch`) | its client | Optional (`ENABLE_MLAT`) | Required | Community | Worldwide, strongest in Australia |
| [planedata.io](https://planedata.io) | Feeder | `feed.planedata.io:30004` | `feed.planedata.io:31090` | None | Commercial | Worldwide |
| [PlaneLookout](https://planelookout.com) | Feeder | `feed.planelookout.com:30004` | `feed.planelookout.com:31090` | None | Commercial | Worldwide |
| [Planescope](https://planescope.app) | Feeder | `feed.planescope.app:30004` | `feed.planescope.app:31090` | None | Commercial | Worldwide |
| [Planespotters.net](https://www.planespotters.net) | Feeder | `feed.planespotters.net:30004` | `mlat.planespotters.net:31090` | None | Community | Worldwide |
| [PlaneTrack](https://planetrack.ai) | Feeder | `feed.planetrack.ai:30004` | `feed.planetrack.ai:31090` | None | Commercial | Worldwide |
| [RadarVirtuel](https://www.radarvirtuel.com) | Own app (`radarvirtuel`) | its client | Optional (`ENABLE_MLAT`) | Optional | Community | Worldwide, strongest in France |
| [RealTraffic](https://rtweb.flyrealtraffic.com) | Feeder | `feed.flyrealtraffic.com:30004` | No | Optional | Commercial | Worldwide |
| [SAN Network](https://www.sannetwork.net) | Feeder | `ingest.sannetwork.net:30004` | `ingest.sannetwork.net:31093` (TCP only) | Required | Community | Worldwide |
| [sdrmap](https://sdrmap.org) | Own app (`sdrmap`) | its client | Optional (`MLAT`) | Required | Community | Worldwide, strongest in Germany |
| [Skydex](https://skydex.online) | Feeder | `feed.skydex.online:30004` | `feed.skydex.online:31090` | Required | Community | Worldwide |
| [SkyTrack Insights](https://skytrackinsights.com) | Feeder | `feed.skytrackinsights.com:32004` | No | Required | Commercial | Australia |
| [Squawk](https://getsquawk.app) | Feeder | `feed.getsquawk.app:30004` | No | None | Commercial | Worldwide |
| [TailNav](https://tailnav.com) | Feeder | `feed.tailnav.com:30004` | No | None | Commercial | Worldwide |
| [TheAirTraffic](https://theairtraffic.com) | Feeder | `feed.theairtraffic.com:30004` | `feed.theairtraffic.com:31090` | None | Community | Worldwide |
| [Ulster Radar](https://ulsterradar.com) | Feeder | `feed.ulsterradar.com:30004` | `mlat.ulsterradar.com:31092` | None | Commercial | Worldwide, strongest in Ireland and the UK |
| [Yonder](https://theyonderapp.com) | Feeder | `feed.skystackaviation.com:30004` | No | Required | Commercial | Worldwide |

Feed addresses are the ones each network publishes for feeders. Networks
marked commercial sell or license the data; the page shows each network's own
words on data use before it is added.

## Stats

`GET /api/v1/adsb-networks` lists every network with what this device sends
it. A sampler in the manager (`src/adsb_stats.rs`) reads them once a minute
while any ADS-B feeder app is installed and keeps 24 hours in memory:

| Network | Where the status comes from |
|---|---|
| Feeder networks | readsb's `/run/readsb/stats.prom` in the feeder: one connection state per network, and how long it has been up; mlat-client's `/run/mlat-client/<host>:<port>.json` for MLAT peers, sync and outliers |
| adsb.lol, adsb.fi | Also asked which feeds reach them from this device's address |
| AussieADSB | Also asked whether it hears the station, by its key (cached 5 minutes) |
| Flightradar24 | `/dev/shm/decoder.txt` (feed status, radar code, aircraft tracked) |
| FlightAware | `/run/piaware/status.json` (FlightAware and MLAT status, stats page, unclaimed feeder ID) |
| Plane Finder | Its client's `/ajax/stats` (bytes sent to its server, messages) |
| AirNav Radar | `/var/log/rbfeeder.log` (packets sent each minute), `/etc/rbfeeder.ini` (sharing key) and the station serial from its log |
| OpenSky Network | The receiver serial from its log |
| ADSBHub | Its log's connected / not connected lines |
| RadarVirtuel | `/data/station_id.txt` and the claim link from its log |
| sdrmap | `/run/feed_ok` after a successful upload |
| Plane.Watch, Airplanes.live | Their own status APIs |
| Every app | Bytes sent per second, from Docker |

Each network row has a status (`off`, `stopped`, `starting`, `connected`,
`disconnected`, `sending` when only data going out is known, or `unknown`),
MLAT state (`mlat_state`), 24-hour uptime in half-hour buckets, feeder IDs,
and links to the network's own check, stats and claim pages filled in for this
device. Keys are never shown whole or put in links: the API is open to the
local network.

AirNav Radar and OpenSky make a sharing key or serial on first start when none
is set. The sampler writes it into the app's settings, so a re-created
container keeps the same station, and the app's settings in My apps show it
whole for claiming. The value is tied to the container it was read from: a
new container's own value replaces it. Pausing and resuming such a client from
Feeds still works after the value is recorded, although the running container
was made with the setting blank.

Client apps refuse to install or re-apply while a required setting (a key, a
password, an email address) is blank.

Parts any other network list can reuse (history buckets, counter rates,
reading files and logs in an app, recording learned IDs) are in
`src/feeder_stats.rs`.

## Not verified yet

Hosts, ports and status files come from each network's published setup and
the client images' sources. None of it has run on a device yet: check a
network's own page ("Check your feed" on its card) after adding it.

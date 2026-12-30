# Airwaves OS app SDK

How to add an app to the Airwaves OS app catalog: the catalog entry, the
screens and web apps it brings, and the screenshots shown on its catalog page.

Every app is a Docker image. The catalog is one JSON file,
`armbian/userpatches/extensions/airwaves-os/config/catalog.json`, installed on
devices as `/etc/airwaves/catalog.json` and served by the manager at
`GET /api/v1/apps/catalog`. Its schema is `CatalogApp` in
`containers/airwaves-manager/src/domain/mod.rs`; the control app mirrors it in
`client/src/lib/api.ts` (airframesio/airwaves-os-control).

## 1. The catalog entry

```jsonc
{
  "id": "my-decoder",                 // lowercase, becomes the container name airwaves-my-decoder
  "name": "My Decoder",
  "version": "1.2.3",                 // must equal the image tag
  "category": "decoder",              // decoder | feeder | visualization | utility
  "description": "One line for the catalog grid.",
  "long_description": "A paragraph for the app page: what it does, what you see once it runs.",
  "image": "ghcr.io/example/my-decoder:1.2.3", // pinned, never :latest
  "icon": null,
  "ports": [{ "container_port": 8080, "host_port": 8095, "protocol": "tcp" }],
  "requires_sdr": true,
  "sdr_types": ["rtl_sdr", "airspy"],
  "decodes": ["acars"],               // signals guided setup offers it for, see below
  "env": { "TZ": "UTC" },             // defaults; install wizard values go on top
  "config_fields": [],                // install wizard fields, see ConfigField
  "command": [],                      // optional exec-form command with {{ENV}} tokens
  "volumes": ["{{APP_DIR}}:/config"], // {{APP_DIR}} = /etc/airwaves/apps/<id>
  "install_notes": ["Shown before the user confirms the install."],
  "outputs": [],                      // section 2
  "suggested_feeds": [],
  "bundled_features": [],             // section 3
  "screenshots": [],                  // section 4
  "links": [{ "label": "Source", "url": "https://github.com/example/my-decoder" }]
}
```

Rules the manager tests enforce (`cargo test baked_catalog`):

- `image` is pinned to a tag and `version` equals that tag.
- An app with `decodes` has `sdr_types`, exactly one required `sdr` field, and
  a default for every other required field.
- A `control_page` feature has a `path`; a `web_app` feature has a `port`
  that the entry publishes as a `host_port`.
- Screenshots live under `/app-screenshots/<id>/` or are https URLs, have a
  caption, and name only features the entry declares.

### Guided setup (`decodes`)

A decoder that lists the signals it receives in `decodes` is offered in guided
setup next to every other decoder for them, on radios of its `sdr_types`. Use
the mode ids of `xng::MODES` (`adsb`, `uat`, `acars`, `vdl2`, `hfdl`, `ais`,
`sonde`, ...). Guided setup gives the app a radio of its own, fills in the
required `sdr` field, and shows the other required fields with their defaults.
No decoder is preselected unless it already does the job on the device. Leave
`decodes` out when the app needs more than that before it can run; rtl_airband,
for example, needs a channel list.

## 2. Outputs

`outputs` say what the app produces, one card each on the app page.

| kind | Use for |
| --- | --- |
| `messages` | Decoded messages (they show on Live messages when the manager can read them) |
| `tracking` | Positions of aircraft, vessels, balloons (they show on the Map) |
| `audio` | Audio streams |
| `web` | A web page served by the container (give `protocol` and `port`) |
| `raw` | Network streams or files for other programs (Beast, SBS, UDP JSON, ...) |
| `metrics` | Prometheus or similar |

Give `protocol` and `port` whenever there is something to connect to. Don't
list an Airwaves OS screen as an output; that is a bundled feature.

### Live message identity (AW-101)

Treat a decoded message's `id` as opaque. The collecting manager assigns it
once, before buffering or forwarding. Preserve it on every copy, including
older IDs from other nodes. WebSocket refresh notifications may cover a
batch. Read the messages themselves to get individual IDs.

New IDs include an installation-local namespace, decoder, receiver scope, session
and record in a digest. XNG contributes its SDR ID when present, process
start time, sequence and timestamp. The auto_rx archive identifies a
sonde and frame time without exposing which tuner heard the frame. For
UDP and log lines the manager assigns a fresh ID per observation, scoped
to the sender and listener or container. The manager keeps its namespace in
`backups/event-node-id`, excluded from station backups. Configuration
repair preserves it. If local storage fails, IDs are stable only within
the manager process and a warning appears in its log.

These IDs correlate copies. They do not prove physical receiver origin,
deduplicate independent UDP retransmissions or identify identical payloads
seen by different collectors. Do not use them for MLAT eligibility.

## 3. Screens and web apps (`bundled_features`)

An app can bring two kinds of user interface. Both are listed in
`bundled_features`, appear on the app page, and can have screenshots.

### Native Airwaves OS screen: `control_page`

A page built into the control app, shown in the sidebar only while the app is
installed. rtl_airband's Airband page and xng's Feed Airframes page are
examples.

```json
{
  "id": "airband-control-page",
  "kind": "control_page",
  "label": "Airband",
  "path": "/airband",
  "entrypoint": "builtin:rtl-airband",
  "description": "Adds the Airband item to the sidebar while installed: ..."
}
```

A native screen is code in airwaves-os-control, so it ships with a control
app release:

1. Add the page under `client/src/pages/` and its route in `client/src/App.tsx`.
2. Read the app's state through the manager (`client/src/lib/api.ts`,
   `client/src/hooks/useAirwavesApi.ts`). Never call the container directly
   from the browser: the manager is the only thing the gateway proxies.
3. Show a useful empty state when the app is stopped, and demo data only in
   demo mode (`demoModeEnabled`).
4. Add the `control_page` feature to the catalog entry. `AppLayout` adds the
   sidebar item from it while the app's container exists; a path that already
   has a fixed sidebar item (such as `/airframes`) is not added twice.
5. Follow the control app's conventions: US English, explicit loading and error
   states, dark and light themes, and phone widths.

`entrypoint` is `builtin:<app id>` for screens in the control app. Other forms
are reserved for screens loaded from the app itself, which is not supported
yet.

### The app's own web UI: `web_app`

The container serves its own web page on a published port: xng's dashboard,
tar1090, AIS-catcher, ACARS Hub. Airwaves OS links to it ("Open" on the app
page) at `http://<device>:<port><path>`. xng's pages can be turned off
(`XNG_WEB_UI=false`): the manager then leaves its port unpublished and the
control app hides the links.

```json
{
  "id": "xng-dashboard",
  "kind": "web_app",
  "label": "xng dashboard",
  "port": 8090,
  "path": "/",
  "description": "xng's built-in web app: a live map, a table of everything heard and a message stream."
}
```

Requirements for the page:

- It works over plain HTTP on the local network, from a different origin than
  the control app, with no sign in (or the app's own).
- It loads its assets from the container or pins CDN assets (SRI); devices
  can be offline.
- One entry per distinct page: xng lists its dashboard (`/`) and its airband
  page (`/airband`) separately.

## 3a. Apps that need another app (`requires` / `provides`)

A feeder that forwards data decoded by another app declares what it needs,
and the apps that can serve it declare what they serve. Plane.Watch and
Airplanes.live do:

```jsonc
// The feeder
"requires": [{
  "kind": "beast",                    // Mode S / ADS-B in Beast binary format
  "label": "ADS-B source",
  "description": "Shown in the install flow.",
  "host_key": "BEASTHOST",            // env key that gets airwaves-<id> or a typed host
  "port_key": "BEASTPORT",            // env key that gets the provider's port
  "providers": ["readsb", "ultrafeeder", "xng"], // apps known to serve it; order doesn't matter
  "allow_custom": true                // a receiver elsewhere on the network may be typed in
}]

// Each provider
"provides": [{ "kind": "beast", "port": 30005 }] // port inside the app network
```

`GET /api/v1/apps/<id>/sources` lists the candidates with `ready`
and, when one can't be picked yet, a `note` and an `action` (`install`, or
`configure` with an `action_path`). Ready ones come first, then installed ones,
then the rest, each by name; no decoder is favored (`recommended` is always
false and stays only for older control apps). xng serves Beast only
while one of its radios is on ADS-B; the manager turns its Beast output on
then, and re-applies xng once if its station file predates that. Installs
and config changes are refused while the chosen source can't serve the
data; updates go ahead with the recorded source. Every provider listed must
`provide` the kind (`cargo test baked_catalog`).

### Optional inputs (`optional_inputs`)

Data an app can also use, but runs without, goes in `optional_inputs`: same
fields as `requires`, with `host_key` and `port_key` in `env` (host blank).
A blank host means none and is never filled in for the owner; a chosen source
is checked like a required one. `GET /api/v1/apps/<id>/optional-sources` lists
the candidates. Keep these out of `requires`: managers before 1.0.85 refuse an
app with any unset requirement. The ADS-B feeders use it for UAT.

### Versioned streams (AW-101)

`requires` declares an input and `provides` declares an output. The manager
matches the wire format in `kind` and all fields of `capability`. For example,
xng advertises this output inside its `provides` array.

```json
{
  "kind": "beast",
  "port": 30005,
  "capability": {
    "version": 1,
    "transport": "tcp",
    "radio": "1090mhz",
    "mode": "adsb",
    "origin": "decoder"
  },
  "image_versions": ">=0.15.0"
}
```

Copy the same `kind` and `capability` into the consumer requirement.
Version 1 accepts `tcp`, `udp` and `http`. Use nonempty, identical radio,
mode and origin identifiers. A decoder origin describes the producing app.
It cannot establish native frame provenance or clock quality. The xng
single-radio check still applies. A visualization cannot supply a stream.

`image_versions` is an optional SemVer range on the output. The manager uses
the running container's tag for an installed app and the catalog tag for an
install suggestion. A digest without a tag cannot satisfy a version range.
An installed app with an unknown or incompatible version offers Configure.
Leave the range off for non-SemVer images. Keep one port per kind across versions.
Older managers use the first port and upgrading a provider does not rewrite
its dependents. The manager excludes a provider with conflicting ports. Both sides may omit `capability` in legacy
catalogs. Update both together because mixed declarations do not match.
Manual network sources remain subject to `allow_custom` and are unverified.

Kinds so far: `beast` (the ADS-B network feeders need it; readsb, Ultrafeeder,
Airspy ADS-B and xng serve it), `sbs` (BaseStation text on port 30003; ADSBHub needs it; readsb,
Ultrafeeder, the ADS-B Networks Feeder and xng serve it, xng older than 0.48
only while ADS-B is its only mode), `uat` and `uat_json` (978 MHz from dump978 or xng 0.48+, raw on port 30978
and decoded on 30979; capability radio `978mhz`, mode `uat`), `nmea` (AIS as AIVDM text over TCP on port 10110, capability
radio `marine-vhf`, mode `ais`; the AIS Networks Feeder needs it; xng serves it
while a radio is on AIS, the AIS-catcher app with `-S 10110`) and `sonde_telemetry` (radiosonde_auto_rx's web API on port 5000,
which the manager reads for the Map; no app requires it yet). A requirement
without `port_key` (1090MHz UK) takes only the host.

ADS-B networks: every app that requires `beast` or `sbs` must be in
`containers/airwaves-manager/data/adsb-networks.json`, and every network there
with `"feed": "app"` needs a catalog app of that id (`cargo test
registry_is_complete`). Networks that take plain Beast go in that file with
`"feed": "relay"` and need no app of their own: the ADS-B Networks Feeder
feeds them. See [ADSB-NETWORKS.md](ADSB-NETWORKS.md).

AIS networks: every network the AIS Networks Feeder can send to is in
`containers/airwaves-manager/data/ais-networks.json` (`cargo test ais_`);
none needs an app of its own. See [AIS-NETWORKS.md](AIS-NETWORKS.md).

`tmpfs` takes in-memory mounts in Docker's `--tmpfs` form
(`"/run:exec,size=64M"`), for images that write logs or run state there.

A feeder network with no image of its own can run another catalog app's
image under its own id: Airplanes.live (`airplanes-live`) is the Ultrafeeder
image with no radio, its map off, `BEASTHOST`/`BEASTPORT` as the source and
`ULTRAFEEDER_CONFIG` naming the network. The manager
(`src/airplaneslive.rs`) makes its feeder UUID once, and drops the MLAT part
of `ULTRAFEEDER_CONFIG` when `ENABLE_MLAT` is false.

A config field with `"format": "uuid"` must hold a non-nil UUID when it is
set or required (Plane.Watch API keys).

## 4. Screenshots

Screenshots appear as a filmstrip at the top of the app page; clicking one
opens a gallery (arrow keys and swipe move between images).

```json
"screenshots": [
  {
    "src": "/app-screenshots/xng/dashboard-map.webp",
    "caption": "Live map of aircraft and vessels, with the table of everything heard",
    "feature": "xng-dashboard"
  }
]
```

| field | |
| --- | --- |
| `src` | `/app-screenshots/<id>/<file>` for images shipped with the control app, or an https URL |
| `caption` | One sentence on what the image shows. Required |
| `alt` | Alt text; the caption is used when absent |
| `feature` | The `id` of the screen or web app shown, so the gallery labels it |
| `width`, `height` | Optional pixel size |

Shipped images go in airwaves-os-control
`client/public/app-screenshots/<id>/`. The gateway serves them, so they work
offline. A catalog can reach devices before the control app that holds its
images; the filmstrip leaves out images that fail to load, but release the
control app first when you add images.

Guidelines:

- 16:10, 1600 x 1000, WebP at quality about 80 (50 to 100 KB each).
- Real data where you can. Mark nothing as demo in the image itself; never
  show the Airwaves OS demo banner.
- Dark theme, the browser chrome cropped off, no personal data (station
  names and tails from your own feed are fine, account emails are not).
- Order: the screen people use most first; 2 to 7 images.
- Only images you may redistribute: the app's own repository under its
  license, or ones you captured yourself.

## 4a. What changed in each version (`changelog`)

Apps with x.y.z versions can list, newest first, what each version brings.
When an Airwaves OS update moves the app to a new version, the Updates page
shows every entry after the version on the device up to the new one.

```json
"changelog": [
  { "version": "0.38.0", "released": "2026-12-13", "changes": ["HFDL can also be sent to HFDL Observer."] },
  { "version": "0.37.0", "released": "2026-12-12", "changes": ["New rail mode, ITC."] }
]
```

The first entry's version must be the entry's `version` (`cargo test`
checks). Write for someone with the device: what they will notice, in US
English, no PR numbers. Keep the entries of earlier versions when you bump.

## 5. Checklist for a new app

1. Catalog entry with a pinned image, outputs and install fields.
2. `bundled_features` for each native screen and each web page the app serves.
3. Screenshots in airwaves-os-control `client/public/app-screenshots/<id>/`
   and listed in the entry.
4. `cargo test` in `containers/airwaves-manager` and `npm run check` in the
   control app.
5. A PR in each repo with a screenshot of the new app page; release the
   control app first, then the catalog.

## Feed route inventory (AW-102)

`GET /api/v1/feed-routes` projects recorded settings without starting or changing
senders. Use `id` as an opaque key. A saved record retains its storage key in
`saved_id`. Native slots and dedicated clients retain their existing configuration
and feeder UUIDs. The `node` and each entry in `sources` are opaque identifiers.
Ultrafeeder outputs include each recorded Beast input and any assigned SDR. Where
there is no unambiguous SDR assignment the source falls back to an app or
network input. No hardware presence or successful delivery is implied.

| Adapter | Inputs represented |
|---|---|
| saved | Typed legacy feed records, including disabled rows. These have no manager sender. |
| dedicated | Plane.Watch and Airplanes.live Beast inputs |
| native | Explicit XNG Airframes mode selections, acarsdec output server and Ultrafeeder inbound and outbound Beast connectors |

A null account, secret reference or consent revision means the metadata is
unknown or absent. Legacy settings do not establish consent to new destinations.
A reference identifies a configuration slot without returning credentials.
The inventory omits inferred XNG defaults and arbitrary decoder command lines.

New duplicate streams and directed loops between recorded local apps are rejected
on feed writes, full configuration updates, JSON imports and explicit app
changes. Repairs can disable or remove a route. Existing conflicts are marked
in `issues` without rewriting the station. The manager compares known network
inputs across adapters and otherwise compares normalized host, protocol and
port. It does not resolve DNS aliases, inspect remote relays or infer an
account from a secret. An ambiguous saved XNG receiver needs review.

### Feed route inspection and saved changes (AW-103)

Use the opaque route ID returned by the inventory in these paths.

- `GET /api/v1/feed-routes/{id}` returns the route, its owning app, other route IDs with the same owner and the owner's container state. A dedicated feeder owns its route even when another app supplies Beast. Ultrafeeder owns both sides of its connectors. An absent container reports `missing`. A Docker lookup that fails after three bounded attempts reports `unknown`. Container state cannot confirm network delivery.
- `POST /api/v1/feed-routes/{id}/preview` takes `{"action":"pause"}`, `{"action":"resume"}` or `{"action":"remove"}`. Preview makes no changes. Live client and shared output changes query Docker. Show the user the effect and any shared owner before proceeding.
- For `update_saved_record` or `remove_saved_record`, send the same action and the returned `revision` to `POST /api/v1/feed-routes/{id}/apply`. A changed record or manager restart requires another preview. Apply returns the updated route or JSON null after deletion. An already paused or resumed record reports `unchanged` at preview and needs no write. A removed ID returns 404 on subsequent requests.

Saved record operations change saved preferences only. They never create a sender.
Removing a saved record also removes its stored key. Pause retains it.
The manager verifies a temporary copy before atomic replacement. A station
that mounts only the config file and prevents replacement will reject the edit.
For `requires_app_settings`, use the owning app's settings. The route API
rejects unsupported native outputs, inbound relay edits and client removal.

### Dedicated client pause and resume

For Plane.Watch and Airplanes.live, show the full scope of
`pause_client_including_mlat` or `resume_client_including_configured_mlat`.
The entire client changes state, including any configured MLAT. The source
decoder keeps running. Send the preview revision and action to the same
apply endpoint. A replacement container or intervening restart invalidates
the preview. Repeating the current state does nothing.

Apply returns the configured route. Its `enabled` flag reserves the route
against duplicates even while stopped. Refresh route details and use
`container_state` for running or exited. Delivery still requires separate
evidence. An unverified resume triggers a stop attempt on the original ID.
After an error, inspect the client before retrying.

Pause relies on Docker's `unless-stopped` policy for the existing container.
Location and image updates stage a stopped replacement (state `created`).
Explicit reinstallation, manual
container starts, restoration and recreation of a deleted container can
start the sender again. No saved credentials are removed.

### Ultrafeeder Beast outputs

Preview and apply support pause, resume and removal of one unambiguous
outbound Beast connector. Use the same action and revision contract as
saved records. Show these effects before the user confirms.

- `restart_ultrafeeder_keep_mlat_settings` briefly interrupts all clients
  using Ultrafeeder, including maps and MLAT. The other connectors and
  MLAT settings stay configured. Pausing a Beast stream does not disable
  an independent MLAT feed to the same network.
- `remove_paused_output` forgets an already paused connector without
  restarting anything.
- `unchanged` requires no apply.

The original connector list stays in `ULTRAFEEDER_CONFIG`. The manager
uses `AIRWAVES_PAUSED_BEAST` to omit paused destinations at container
creation. Retain both fields across configuration edits. Reinstalling
from defaults or recreating with an older manager that ignores the pause
list can reactivate outputs.

The manager checks ownership, the live connector list and the image before
switching containers. It checks Docker state and settings before saving
and attempts to restore the prior container on failure. A successful
change does not confirm network delivery. After a host interruption or
rollback error, inspect Docker and the saved settings before retrying.

### acarsdec output server

Preview and apply support pause, resume and removal of the recorded
`OUTPUT_SERVER` route. The effect `restart_acarsdec_keep_other_outputs`
briefly interrupts decoding, including local messages. It preserves radio
settings and `ACARSDEC_COMMAND_EXTRA`. Independent command-line outputs
can still send to the same network. The action only controls the output
server shown in the preview.

Pause retains the destination and sets `AIRWAVES_PAUSED_ACARS_OUTPUT` in
the manager's saved environment. On every container creation the manager
omits that internal flag and explicitly blanks the server, port and mode
to suppress image defaults. Keep the flag in configuration backups.
Older managers that ignore it may resume forwarding after recreation.

Resume checks the saved TCP, UDP or ZMQ settings and rejects duplicate
routes. A local ACARS Hub destination requires the hub to be installed.
Remove clears the destination and local forwarding preference. Removing
an already paused output has effect `remove_paused_output` and requires no
restart. As with Ultrafeeder, apply checks Docker settings and attempts
rollback if verification or saving fails. Use separate delivery evidence.

### XNG Airframes sessions

Use `pause` or `resume` for a recorded XNG Airframes route with a unique
serial and mode in the managed station file. Preview reports
`restart_xng_keep_other_sessions`. Explain that the restart briefly
interrupts **all** XNG receivers. Only the selected session's Airframes
feed flag changes. Local decoding continues after restart. Other outputs,
including independent sonde uploads and ATC audio, have separate settings.

Apply requires a running managed XNG container with a numeric release tag
of 0.43.2 or later and the station directory mounted at `/etc/xng`.
Changes to the station file, app settings or container invalidate the
preview. The manager checks the restart and file contents before saving,
and attempts to restore the previous file and restart on failure.
These checks do not confirm network delivery.

Paused sessions remain visible with `enabled` false. Retain
`AIRWAVES_PAUSED_XNG_SESSIONS` in saved app settings for regeneration.
Earlier managers that ignore it can reactivate forwarding on reconfigure.
Use XNG settings to remove a decoder or change global sharing. Route
removal, inferred defaults and ambiguous or serial-less sessions are
outside these controls.

On startup the manager checks the generated station file against saved
pauses before recreating XNG. If an interrupted resume left a paused
session enabled, recovery disables it and requests a reload for a running
client. It retries during reconciliation. Recovery never enables sharing
or starts a manually stopped client. If Docker starts XNG before the
manager recovers, forwarding can occur during that interval.

### Guarding ADS-B receiver edits (AW-104)

Plane.Watch and Airplanes.live status responses include an opaque
`receiver_revision`. Send that value in the JSON body of `POST /api/v1/apps/install`
for a new receiver or `PUT /api/v1/apps/{id}/config` for an installed receiver.
When supplied, the manager checks the device, destination, recorded apps,
station settings, Docker container ID and client state under the route edit
lock. Location edits and manual container actions take the same lock.
Installation requires both the record and container to be absent. Updates
require one record and a running, stopped or newly created managed container.

Guarded writes stage a replacement and recheck ownership, name and state
after the image pull. A name conflict fails without removing the conflicting
container. A stopped receiver stays stopped. If the manager cannot verify
the new configuration on disk, it removes the staged receiver and attempts
to restore the previous one. A disconnected HTTP request leaves the guarded
operation running. Check My Apps before retrying after a timeout or rollback
error.

On a mismatch, refresh status and ask the user to review the new settings.
Never retry the write without the revision. The field is optional for existing
callers. A manager restart invalidates outstanding revisions. The revision does
not establish delivery, replace route apply tokens or lock external Docker edits.

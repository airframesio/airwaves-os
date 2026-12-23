# Airwaves OS radio roadmap

**December 20, 2026 · Proposed product plan · Aircraft, marine and space first**

A new owner should be able to pick **what they want to receive**, see the first real result, and choose who gets a copy. A returning owner should be able to tell in a few seconds what the station heard, what changed and what needs attention. Both should work without an Airframes account for local use.

**Start with the Feeds screen.** Count a decoded message once. Show what each destination actually acknowledged. Then take one aircraft, one marine and one satellite workflow all the way from the antenna to a useful result before expanding the catalog.

[Evidence](#what-we-have-and-where-it-breaks) · [First release](#first-release) · [Shared work](#shared-work) · [Aircraft](#aircraft) · [Marine](#marine) · [Space](#space) · [Networks](#sharing-networks) · [Catalog](#app-catalog) · [Acceptance](#how-to-call-the-core-complete) · [Future hobbies](#after-the-core)

## Delivery order

Each **AW-###** identifies one backlog item permanently. Use it in issues, pull requests, fixtures and release notes. Keep the ID if the priority changes. The implementation register below tracks the first release. Later items start **proposed**. A reference in another row points to the same item. The release IDs below are also the acceptance decisions for each milestone.

| ID | Priority and milestone | Outcome required to advance |
|---|---|---|
| **AW-090** | P0 · M0 · Trust | AW-001 through AW-009 pass or the affected action is explicitly unavailable. Local reception and verified existing routes survive upgrades. No new external route ships before its applicable P0 checks pass. |
| **AW-190** | P1 · M1 · First results | Demonstrate an aircraft, a vessel and a real weather image in three separate clean setups. Enable two eligible aircraft destinations, stop one and verify the local map and second route continue. No terminal or manual port entry. |
| **AW-290** | P1 · M2 · Core complete | All mandatory P0 and P1 paths pass the release checks below, including live pilots for all three domains. The published compatibility matrix states exactly which devices, modes, apps and destinations passed. This unlocks future hobby pilots. |
| **AW-390** | P2 · M3 · More choice | Promote each remaining aircraft, marine or space option separately after its own proof. Unavailable packages and networks stay labeled or hidden. An optional integration cannot delay an unrelated fix. |
| **AW-490** | P3 · M4 · Other hobbies | After AW-290, test one new hobby at a time in the order below. Admit the next only when the prior pilot has a measurable local result and an owner. P2 fixes to the core take precedence. |

P0 protects accuracy, data sharing and the ability to run an advertised path. P1 is the minimum complete product. P2 adds alternatives and specialist hardware. P3 is deliberately deferred. Milestones are evidence gates, with no assumed staffing or calendar dates. M1 work can proceed against isolated test receivers during M0. M0, M1 and M2 are sequential. After M2, each M3 option can ship independently and M4 pilots may begin. Leads identify responsibilities that can belong to the same engineer.

## What we have and where it breaks

The following findings and counts describe the original audit baseline, before the implementation work below. It includes neither a hardware run nor a production delivery test. GitHub main at review was [OS 8e78563][os] and [Control 688a776][control], preparing 1.0.78 with [XNG 0.43.1][xng]. The [stable manifest][stable] at that revision targeted 1.0.77 and [its catalog][stablecat] pinned XNG 0.43.0. An installed app may differ from both. Recheck the running image before reproducing a finding.

The [baked catalog][catalog] has **18 apps** — 12 decoders, 3 feeders, 2 visualizations and 1 utility. There are **27 feed suggestions across 14 apps**, including local connections, custom outputs and repeat networks. Only Plane.Watch and Airplanes.live declare required inputs through the dependency schema. Four apps declare provided inputs. Seven include screenshots and two have version histories. These counts measure metadata coverage.

| Evidence and resulting work | What the owner experiences |
|---|---|
| [Generic feed records][feedhandler] and [Control Feeds][feeds] · AW-001, AW-104 | The handler persists records. No sender for those records was found. Control uses enabled state and repeats a decoder rate for each route. A running XNG container can be labeled “sending” even when a network refuses a mode. Dedicated paths such as [XNG][gateway] and [Plane.Watch][pw] already expose better evidence. |
| [Sharing summary][stationstep], [manager station writer][station] and [XNG router][router] · AW-002 | The summary reads the primary mode per radio. More modes can share that radio. Some choices labeled local, including STD-C and DSC, can become routable if a gateway advertises them. This is a consent risk. No live disclosure was established. |
| [Beast formatter][beast] and [runtime][runtime] · AW-004 | A shared XNG stream can convert UAT and HFDL positions into synthetic Mode S frames for displays. Feeding that stream back as native 1090 MHz reception could skew network data or multilateration (MLAT). |
| [Setup planner][planner] and [apply step][setup] · AW-110, AW-111 | The existing wizard already checks radio bandwidth, shared use and host resources. It can finish at install success, leaving the owner to distinguish a quiet band from a failed receiver. |
| [Tracking][tracking], [map][map] and [live messages][messages] · AW-115, AW-117, AW-201, AW-301 | The collector knows readsb, AIS-catcher, auto_rx and XNG. Standalone dump978 and Ultrafeeder need coverage. Browser-added tracks enter the range calculation. Message tiles count the full recent buffer even after filtering. |
| [Local statistics][stats] and [device analytics][analytics] · AW-116 | Minute buckets cover up to 24 hours in memory, including forwarded messages. A manager restart loses them. Eligible linked devices already have separate five-minute analytics uploads. |
| [App SDK][sdk] and [catalog][catalog] · AW-401, AW-501 | The catalog already describes outputs, built-in screens, app web pages and dependencies. A declared web port or output alone gives no assurance that the pinned image produces a usable result. |

## First release

### AW-090 implementation register

The first changes target the 1.0.79 sources. Follow each PR for current review and merge status. A merge does not update an installed receiver. Ship Control and the manager together. In particular, older managers require a station ID, and older Control versions cannot send the restore confirmation.

| Reference | Implementation | Evidence and release decision |
|---|---|---|
| AW-001 | [Control #148](https://github.com/airframesio/airwaves-os-control/pull/148) | Server-rendered feed fixtures cover a refused route, a quiet source, an unavailable manager and two destinations sharing 100 messages/min. Saved-only creation is unavailable. Check the receiver display after a disconnect. |
| AW-002 | [OS #193](https://github.com/airframesio/airwaves-os/pull/193) and [Control #149](https://github.com/airframesio/airwaves-os-control/pull/149) | New stations start local. Explicit session settings exclude private modes, including secondary modes. Check consent again after sign-in, gateway fallback and reboot. Legacy flags alone cannot reconstruct consent history. |
| AW-003 | [OS #192](https://github.com/airframesio/airwaves-os/pull/192), [OS #197](https://github.com/airframesio/airwaves-os/pull/197) and [Control #150](https://github.com/airframesio/airwaves-os-control/pull/150) | Test keep, replace, clear, reorder and restore with marked credentials. Redacted reads still leave local configuration and intentional encrypted backups sensitive. Check log streams after rotation and verify the support bundle separately. |
| AW-004 | [OS #196](https://github.com/airframesio/airwaves-os/pull/196) | Restrict the current XNG socket to one 1090 receiver without UAT or HFDL. MLAT requires a verified clock. Keep mixed capture local until native receiver provenance and tick continuity are proven. |
| AW-005 | [OS #195](https://github.com/airframesio/airwaves-os/pull/195) | Unverified presets stay hidden. Verify station attribution with an approved pilot before enabling them. Local Hub ports remain independent. |
| AW-006 | [OS #194](https://github.com/airframesio/airwaves-os/pull/194) and [Control #151](https://github.com/airframesio/airwaves-os-control/pull/151) | A loopback v0.71 source build with `-N` and sharing off returned an empty list and then MMSI 366730000 after replaying upstream SAMPLE_A. HTTP fixtures exercise the same response, errors and stale data. Verify the pinned container and map on a device. |
| AW-007 | [OS #195](https://github.com/airframesio/airwaves-os/pull/195) | SatDump installation and reconfiguration stay unavailable pending per-architecture product tests. Existing containers are left in place. |
| AW-008 | [Control #150](https://github.com/airframesio/airwaves-os-control/pull/150), [OS #198](https://github.com/airframesio/airwaves-os/pull/198) and [Control #151](https://github.com/airframesio/airwaves-os-control/pull/151) | Classification is read-only. Duplicate rows are flagged and distinct custom targets survive. Rehearse the previous-settings preview and restore on a spare receiver before approving an upgrade. |
| AW-009 | [XNG #462](https://github.com/airframesio/xng/pull/462) and [OS #199](https://github.com/airframesio/airwaves-os/pull/199) | The affected image builds lacked native HF+ support. Bookworm's standard Soapy modules cover the regular Airspy. Keep the affected HF+ path unavailable and leave [#170][hfissue] open through the one-hour and reconnect test. |

**AW-090 release record.** Keep this gate open until each available path passes its checks below. Record the image digest, architecture, radio model, app and manager revisions, sanitized input, observed outputs and rollback result. Start AW-101 with capability fixtures while live checks are outstanding. Do not expose additional external destinations before their checks pass.

**Suggested review order**

| Batch | References | What can ship independently |
|---|---|---|
| Status correction | AW-001, AW-003 | Correct the visible counts and status with a backward-compatible, redacted read model. Disable unsupported creation actions. |
| Sharing and receiver safeguards | AW-002, AW-004, AW-008 | Validate the planned sources against existing routes before migrating. Require a preview for every newly enabled route. |
| App compatibility | AW-005, AW-006, AW-007, AW-009 | Run four independent reproductions. Publish the working combination or a clear limitation for each. |

| ID | P0 · M0 lead | Change | Required proof |
|---|---|---|---|
| **AW-001** | Control | Stop inferring delivery from saved settings or uptime. Reuse the [XNG connection card][connection] data, Plane.Watch status and [Airplanes.live status][apl]. Label older or missing evidence honestly. | One source at 100 messages/min and two enabled routes still shows 100 decoded/min. A refused route, an idle source and an unavailable manager all look different. No false “every mode” text. |
| **AW-002** | Manager + XNG | Build the sharing review from every actual session and payload class. New installs start local. Use explicit session exclusions where supported, plus separate controls for voice, drones, telemetry and location. Preserve proven prior choices. | A private secondary mode remains private after a gateway gains support, reboots, fallback transport, sign-in and an app update. A local setup needs no account or public station ID. Generate a private internal ID if required. |
| **AW-003** | Manager | Replace readable feed keys in [feed records][feedhandler] and [general configuration][config] with secret references. Support keep, replace and forget. Redact headers, credential-bearing URLs, logs, previews, heartbeat and support exports. | A marked test key never reappears on a read or export. Editing a label retains it. Rotation works. Restoring to different hardware requests confirmation before resuming routes or reusing station identity. |
| **AW-004** | XNG + Manager | Tag each event at capture with receiver, origin and clock. Separate native per-receiver Beast from fused display output. Require one stable sample clock for MLAT. Block unproven sources and explain unsafe combinations. | In a two-radio 1090 + UAT + HFDL test, only the selected radio’s real frames reach the test feeder. Zero synthetic, replay, external or returned MLAT records. Missing sample ticks disable MLAT alone. |
| **AW-005** | Catalog + Ingest | Reconcile every Airframes suggestion with the [wire formats][ingest]. The catalog suggests TCP 5550 for acarsdec and TCP 5555 for dumpvdl2. The reference expects UDP 5550 and UDP 5552 or TCP 5553 respectively. Keep local Hub inputs separate. | Decode a known record per transport into a controlled sink and confirm station attribution on an approved live pilot. Wrong format, DNS failure and wrong port surface separately. Never infer transport from a port alone. |
| **AW-006** | Manager + Marine | Test the exact AIS-catcher v0.71 launch. The manager requests `/api/ships` while the [upstream handler][aisui] lists JSON-suffixed paths. Validate status, schema and field units before reporting success. | A known vessel appears in both views. Valid empty, 404, changed schema and stale data show four different states. Suppress unsupported views until fixed. |
| **AW-007** | Catalog + Space | Verify SatDump’s image per architecture. The [pinned build][satbuild] uses an ARM64 suffix. Its [launcher][satlaunch] reads `RUN_CMD`. The catalog supplies neither an architecture choice nor a capture command. | On each claimed architecture, pull the exact digest, start an approved pipeline with generated arguments, probe the actual UI, write a product to a persistent volume and reopen it after restart. Hide unsupported combinations. |
| **AW-008** | Manager + Control | Inventory native app settings, saved-only records, custom endpoints and duplicate suggestions. Migrate working routes without recreating senders. Mark ambiguous rows **Needs review** and store an undo snapshot. | Upgrade a mixed station twice. No new transmission, lost key, identity change or double feed. Two custom targets on one app survive independently. A downgrade restores the prior settings safely. |
| **AW-009** | QA + Manager | Reproduce [Airspy HF+ HFDL restart report #170][hfissue] on the reported version and the intended release. Check serial normalization, driver, converter, tuning and startup logs. Treat the cause as open. | A valid configuration streams for an hour and survives unplug/replug. A bad one stops retrying with a specific recovery step. Record hardware, image and result in the issue before closing. |

## Shared work

### What the owner sees

**Setup** asks “What would you like to receive?” with examples of the results. **Overview** leads with the last useful output and one next action per problem. **My Apps** shows what each app consumes and produces. **Feeds** is the single place to see every external destination. The catalog remains available to experienced owners. Settings holds hardware, accounts and advanced options.

An illustrative aircraft card after setup would say **“23 aircraft in the last 5 minutes · last position 4 seconds ago”** with **Open map** and **Share**. A marine station could say **“Listening on both AIS channels · no valid messages yet”** with **Check antenna**. A satellite station could say **“Next pass in 38 minutes · radio reserved”** with **View schedule**. These examples use illustrative numbers.

| ID | Stage · lead | Deliverable and acceptance test |
|---|---|---|
| **AW-101** | P1 M1 · Manager | Extend [requires and provides][sdk] into versioned input/output capabilities. Match format, direction, transport, radio, mode, source origin, installed version and availability. Carry an event ID scoped to node, receiver and session across every copy before AW-120. A tracking map cannot qualify as a raw source. A compatible missing source offers Install or Configure. |
| **AW-102** | P1 M1 · Manager | Keep a stable route ID plus node, physical source, data class, destination account, adapter, consent revision and secret reference. Reject cycles and equivalent routes across native, dedicated and custom paths. Preserve existing UUIDs. Two independent receivers remain distinct. |
| **AW-103** | P1 M1 · Manager | Implement preview, apply, inspect, pause and remove for native app settings, managed clients and local relays. Verify readback, retry transient failures with bounded backoff, isolate slow targets and roll back failed edits. Reapplying an unchanged plan causes no restart. A stopped route stays off after reboot. |
| **AW-104** | P1 M1 · Control | Make Feeds the shared destination picker from Setup, My Apps and Overview. Show compatible choices first, missing prerequisites on demand and advanced custom endpoints last. Show exactly what leaves and who gets it. A ready user can check several networks and apply once. One failing choice leaves the others intact. |
| **AW-105** | P1 M1 · Manager + Control | Give every route a status derived from the evidence table below. Carry observation time, last good time, cause, scope and a next action through API, dashboard, [linked device summary][link] and detail. Simulate a network outage, expired credentials and recovery. No stale green badge survives. |
| **AW-106** | P1 M2 · Manager | Support an advanced, named LAN output per compatible format, with inbound versus outbound direction explicit. Validate destination and limit redirection. Prove two targets can be edited independently, loops are refused and stopping one preserves the other. |
| **AW-110** | P1 M1 · Control | Offer goal presets for “See planes”, “Read aircraft messages”, “Listen to airband”, “Track ships” and “Get satellite images”. Reuse the planner and signal check. Preview antenna, band, conflicts, storage and optional downloads. A single narrow receiver cannot silently take on 1090 MHz and marine VHF together. |
| **AW-111** | P1 M1 · Control | Continue guided setup through radio open, data arriving and first valid output, per requested mode. Persist progress per device. A quiet receiver gets troubleshooting, a scheduled pass gets a return time, and partial success survives refresh. Show a clearly labeled local sample only on request. |
| **AW-112** | P1 M1 · Control | Add an Outputs view to [My Apps][myapps] with source, freshness, recent example, counts and links to filtered messages, map, audio, products, web UI and destinations. Retain node, app, radio and mode across navigation. One click from Overview opens the result. A disabled web UI has no dead link. |
| **AW-113** | P1 M1 · Control | Finish or remove inert controls including Manage defaults, feed edit and View all logs. Give loading, empty, quiet, stopped, unsupported and error states different text and recovery. Verify phone width, keyboard, focus return, both themes and status without color. |
| **AW-114** | P1 M2 · Manager | Prefer structured APIs, events and decoder counters over log parsing. Mark fallback estimates. Track original node, receiver, mode, event time, ingest time and live, forwarded, imported or replay origin. Replay the same capture via logs and UDP without double counting or suppressing distinct repeated transmissions. |
| **AW-115** | P1 M2 · Control | Correct [Live Messages][messages] filters, entity types and summary scope. Label the 500-row browser buffer, show full-window counts separately, offer parsed fields before raw data, pause/resume and a bounded redacted export. Filter to one AIS source and see only its vessels and time span. |
| **AW-116** | P1 M2 · Manager | Keep the fast minute view. Add local five-minute rollups for 7 days and daily totals for 90 days, initially capped at 64 MiB with batched writes. Use UTC buckets, report gaps and resets, store no raw payloads in rollups. Restart and disk-full tests retain accurate partial history. Existing cloud entitlements and upload choices remain independent. |
| **AW-117** | P1 M2 · Control + Manager | Separate own reception from fleet, external overlays and demo data. Rebuild or version old range outlines. A local 40 km track and an imported 400 km track leave local range at 40 km. Show combined entities once with each contributing source available. |
| **AW-118** | P1 M2 · Control | Compare today with the same elapsed period yesterday, show missing coverage and correlate gain, antenna, version or restart changes with rates, sample drops, temperature and CPU. Show receiver loss immediately. Suppress low-traffic warnings outside a pass or without a baseline. One problem produces one alert and one recovery. |
| **AW-119** | P2 M3 · Manager | Extend the existing diagnostics with an owner-previewed, time-limited support bundle and opt-in LAN metrics. Include versions, sanitized errors, source graph and counters. Test on a disconnected node and verify no credentials, precise position, message bodies or audio are exported by default. |

### Everyday usability

| ID | Stage · lead | What has to get easier |
|---|---|---|
| **AW-130** | P1 M1 · Setup | Carry the user from flashing to the right device. Show board, boot progress, local address and a fallback when name discovery fails. Verify first login, password change and resuming setup from a second browser without losing the plan. |
| **AW-131** | P1 M2 · Control | Put current activity, last useful result and the most important fix above CPU graphs. On a phone, show the selected node and time range throughout. In a ten-second test, at least four of five operators identify the quiet radio and failed destination without opening logs. |
| **AW-132** | P1 M2 · Manager + Control | Tie diagnostics to a specific radio. Show its friendly name, antenna, app, listening band, signal, overloads and last successful decode. Guide the owner from an unplugged receiver, competing app or poor signal to a safe fix. Preview which other modes would be interrupted. |
| **AW-133** | P1 M2 · Design | Use one name per concept across setup, catalog and settings. Introduce plain-language results before protocol names. Remember units and time zone, show absolute time on demand and retain filters on Back. Verify long station names, 200% zoom and light and dark themes. |
| **AW-134** | P1 M2 · Control | Treat install, update, migration and uninstall as reversible changes. Preview dependent apps, lost history and routes affected. Removing a source must offer another source or a pause. Reopening an interrupted operation shows the actual outcome and one recovery action. |

### How a checkbox works

AW-104 offers **Check** for a compatible route with all prerequisites satisfied, **Enter key** for a one-time credential, **Set up** for enrollment, a client or an assigned endpoint, and **Unavailable** when the installed versions cannot safely deliver. Once set up, each route becomes a reversible checkbox. MLAT, audio and additional data classes have independent choices. No “enable all” action bypasses disclosure.

| AW-105 display | Minimum evidence | What the user can do |
|---|---|---|
| Local only / Paused | No active external sender for that choice | See local results or resume |
| Needs setup / Saved only | Missing prerequisite or unexecuted legacy record | See the missing step and review changes |
| Listening / Waiting for pass | Radio opened or reservation valid, no valid event yet | Inspect signal or next pass |
| Connected | Transport or provider session established | Inspect the last valid source event |
| Sending | A recent write or an increasing sender counter on this route | See the last send and units. For UDP show “Receipt unknown” |
| Seen by network | Fresh provider evidence scoped to this station, key or observation | Open the provider record. IP-only evidence says “Seen from your network” |
| Stale / Refused / Failed | Expired proof, explicit refusal or a named error | Keep last success visible, explain why and offer a targeted fix |

A gateway accepting a session does not prove that it stored every message. Show separate fields for session, last write and provider evidence. Use each adapter’s documented check interval and expiry. With two missed checks, mark evidence stale unless the provider specifies a longer reporting delay. Never invent zeros for unsupported measurements.

### What the numbers mean

| ID | Stage · lead | Measurement and reproducible check |
|---|---|---|
| **AW-120** | P1 M1 · Manager | Count valid decodes once per original event at its receiver. Count attempts, successful writes, retries, drops and acknowledgments separately per route. Show the existing five-complete-minute rate with actual observed minutes on startup. In a 500-event, five-minute fixture with two routes, show 100 decoded/min even if one retries every event. |
| **AW-121** | P1 M2 · Control | Aircraft metrics include unique aircraft with usable identities, position yield, per-band rates, range by bearing, coverage time and MLAT sync. Datalinks show frames and valid messages by channel. Audio shows active channels, calls and listening time. Identity collisions and bad positions cannot increase reach. |
| **AW-122** | P1 M2 · Control | Marine metrics include distinct valid MMSIs, vessels versus aids and base stations, valid messages by channel, multipart failures, positions and age. A two-fragment report counts as one complete message. A static report alone creates no position. |
| **AW-123** | P1 M2 · Control | Space metrics follow scheduled, attempted, locked, decoded and saved passes. Show skipped reasons, valid frames, data age, processing time and storage. Two successes, one failed attempt and one conflict show 2/3 attempted successes and one skip. Separate Iridium channel activity from ACARS and satellite passes. |

## Aircraft

**Reference build:** one compatible 1090 MHz receiver → XNG or readsb → local aircraft map → optional Airplanes.live and Plane.Watch. One chosen source supplies multiple destinations. No second decoder takes over the radio.

| ID | Stage · lead | Deliverable and acceptance test |
|---|---|---|
| **AW-201** | P1 M1 · Manager | Verify XNG, readsb and Ultrafeeder separately on the same 1090 fixture. Discover the actual internal interface, including JSON or protobuf where applicable. Show position, source, age and aircraft with no fix. Offer tar1090 the selected source instead of assuming readsb. Explain host port conflicts before install. |
| **AW-202** | P1 M2 · Aircraft | Finish US 978 MHz UAT with XNG and [dump978][dump978]. Mark direct UAT, TIS-B and ADS-R origins. Show available FIS-B products with time and expiry. A shared aircraft has one track with separate sources. No UAT-to-1090 export. |
| **AW-203** | P1 M2 · Aircraft | Build a “Read aircraft messages” path for ACARS, VDL2 and HFDL. Offer XNG or acarsdec, dumpvdl2 and dumphfdl. Connect compatible outputs to [ACARS Router][acarsrouter] and ACARS Hub. A known message on each link opens in context, reaches its selected consumers once and stays visible if the WAN fails. |
| **AW-204** | P1 M2 · Control | Show ACARS carried over multiple links, decoded ADS-C positions and CPDLC text when present. Link a message to a track only on defensible identity and time matches. Ambiguous callsigns stay unlinked. Show original link, units and decode confidence. |
| **AW-205** | P1 M2 · Audio | Unify XNG and rtl_airband channel setup, activity meter, local listening, recent calls where supported and stream checks. Keep recording, transcription and ATC publication separate. Verify a silent channel, a real call and a failed stream with headphones on a phone. |
| **AW-206** | P1 M2 · Radio | Give ADS-L, FANET and supported Remote ID modes an aircraft-specific view and hardware/region checks. Classify gliders and drones separately. Preserve identity boundaries, keep sensitive details local by default and never turn an RF detection alone into a position. |
| **AW-207** | P2 M3 · Radio | Provide expert VOR, ILS and DME monitor presets with explicit channels, validity flags and units. Test a known signal and silence. Label as hobby observations, unsuitable for navigation. |

## Marine

**Reference build:** a marine VHF antenna → XNG AIS or AIS-catcher → local vessel list and map → optional Ship Feeder. Local vessel history must continue if a remote network stops accepting data.

| ID | Stage · lead | Deliverable and acceptance test |
|---|---|---|
| **AW-301** | P1 M1 · Marine | Following AW-006, give both AIS engines a vessel list and map with MMSI, name, class, last position, speed, course, source, channel and last heard where available. Assemble static and dynamic reports, retain leading zeros, distinguish unknown from zero and age out tracks. |
| **AW-302** | P1 M1 · Manager | Add an internal NMEA AIS capability. [XNG supports NMEA outputs][router] that the manager omits. Configure the producer to send and [Ship Feeder][ship] to listen on the private app network. Its current input hint resembles a remote source address. Verify the pinned image and a known sentence arriving once from each producer, tested separately. |
| **AW-303** | P1 M2 · Marine | Keep received NMEA fragments and checksums intact through sharing. Test interleaved multipart messages, corruption, reconnect and a slow sink. A real receiver feeds two independent targets without forwarding map overlays, simulated traffic or generated own-ship positions. |
| **AW-304** | P1 M2 · Radio | Add separate MF/HF and VHF channel 70 DSC profiles. [XNG supports both][dsc] while the current manager models only the lower band. Radio selection uses fitted bandwidth and antenna. Each fixture yields the expected call and a quiet channel stays quiet. |
| **AW-305** | P1 M2 · Control | Give NAVTEX, DSC, VDES and maritime Inmarsat-C distinct inbox filters, message type, station or channel and age. Link a valid received coordinate to the map. Malformed or missing positions stay in the inbox. Distress messages remain local by default with no automatic emergency action. |
| **AW-306** | P2 M3 · Marine | Offer a network or serial AIS receiver without requiring a USB SDR. Verify source identity, reconnect, duplicate suppression and explicit outbound rights. Feed a read-only local [Signal K][signalk] consumer using AW-505. |

## Space

**Reference build:** compatible weather-satellite antenna and receiver → predicted pass → reserved capture → SatDump product → local gallery. A predicted track is useful planning information. The proof of reception is a decoded product. Satellites, satellite communications and high-altitude balloons have separate results.

| ID | Stage · lead | Deliverable and acceptance test |
|---|---|---|
| **AW-401** | P1 M1 · Space | After AW-007, qualify one currently transmitting, regionally receivable weather downlink. Assess [METEOR M2-4 LRPT][meteor] first. Record spacecraft ID, last verified transmission, pipeline, band, sample rate and antenna. Check availability before enabling. [Retired NOAA-15/18/19][noaa] belong in replay examples only. |
| **AW-402** | P1 M1 · Manager | Integrate [SatDump Autotrack][autotrack] with station position, synchronized clock, fresh orbital elements and radio reservations. Show local time, UTC, peak elevation and missed-pass reasons. An overlapping continuous receiver wins by default. An explicitly borrowed radio always returns after failure or restart. |
| **AW-403** | P1 M1 · Control | Show capture, signal lock, decode, thumbnail and full-resolution download per pass, including partial and failed products. Index only completed files, save provenance and enforce a storage quota. A browser refresh or restart preserves the result. Discard raw IQ by default and never fill the OS volume. |
| **AW-404** | P1 M2 · XNG | Close the Iridium path from satellite and beam observations through channel activity and ACARS to station attribution. Show separate counters and gateway-only telemetry availability. A valid no-ACARS interval registers activity. Test UTC, restart and gateway refusal. Exclude subscriber identities, private payloads, terminal fixes and audio from exported activity. |
| **AW-405** | P1 M2 · Radio | Support realistic Inmarsat Aero and STD-C plans, including multiple channels within one compatible capture when the installed XNG supports them. Explain antenna, converter offset and gain. Two in-band channels decode separately. Older images or excessive spans produce an actionable warning. |
| **AW-406** | P1 M2 · Space | Add the dedicated ground-station client in AW-507 and schedule a real, authorized observation through AW-630. Reserve a compatible radio without interrupting continuous feeds. Show the observation ID, local artifacts and provider result independently. |
| **AW-407** | P1 M2 · Radio | Verify the existing XNG and radiosonde_auto_rx atmospheric paths against the same RS41 fixture, including time, altitude, serial, frame and sensor validity. Merge tracks across sources while preserving source evidence. Show scan, lock, ascent, descent and last fix. Count these separately from spacecraft. |
| **AW-408** | P2 M3 · Space | Offer dedicated GOES HRIT reception via a proven SatDump pipeline or AW-509. Check region, dish, LNA, bandwidth and continuous radio availability. A complete image and a missing segment appear differently. No pass countdown for a fixed geostationary target. |
| **AW-409** | P2 M3 · Radio | Offer C-band Aero only with a compatible downconverter and verified tuning offsets. Verify a known feeder-link capture and distinguish it from L-band traffic. |
| **AW-410** | P2 M3 · Radio | Add a separate 1680 MHz sonde profile when the installed XNG supports its wide channel. Replay LMS6-1680 and reject a narrow 400 MHz plan. |
| **AW-411** | P2 M3 · Radio | Verify local 406 MHz COSPAS-SARSAT observations with a labeled offline fixture. Distinguish beacon classes and simulated coordinates. Keep external sharing off. |

## Sharing networks

Each row is a separate adapter decision owned by the domain maintainer with Manager and Control. **Check** describes the intended experience once the right data source is ready. These are proposed integrations unless labeled existing. A provider’s current documentation, appropriate permission to distribute a client and a working test on the pinned version are prerequisites for promotion. An issue is a lead, never proof of an available service.

### Aircraft and Airframes

The first demonstration pairs AW-602 with AW-603 on one verified Beast stream. For a ready receiver, check Airplanes.live, paste a Plane.Watch key once, then apply. Pull the key in a test environment. Only Plane.Watch should fail. Local decoding and Airplanes.live must continue.

| ID | Stage | Network and setup | Implementation and proof |
|---|---|---|---|
| **AW-601** | P1 M1 | Airframes · existing, confirm station | Reuse XNG gateway status per supported mode. Test a real ACARS or VDL2 station, fallback and a refused mode. Show the correct suffix and last server activity where available. Offer 1090 and UAT only to compatible partner routes. |
| **AW-602** | P1 M1 | [Airplanes.live][apljoin] · existing, Check | Use the installed client or one managed network-only instance, preserve UUID and eliminate duplicate suggestions. Surface its manager endpoint in Control. Two feeders behind one public IP cannot each claim station-specific receipt. |
| **AW-603** | P1 M1 | [Plane.Watch][pwjoin] · existing, Enter key | Reuse its required Beast input and UUID validation. Show station-specific last seen, source health and separate MLAT status. Rotate a bad key without touching the receiver. |
| **AW-604** | P1 M1 | MLAT · separate choice per network | Extend [location checks][location] with declared height units and datum, accuracy, source clock and exact-location consent. Reject mixed streams and feedback loops. Approximate coordinates disable MLAT and explain why. Keep ordinary ADS-B where the provider allows it. |
| **AW-605** | P1 M2 | [TheAirTraffic][tat] · suggested today, Check | Turn both catalog suggestions into one managed route. Reuse an existing compatible Ultrafeeder or network-only client. Confirm one outbound stream, optional independent MLAT and a working status link. |
| **AW-606** | P1 M2 | [adsb.lol][lol] · Check | Offer its 1090 output after contribution terms are shown. Verify add, pause and restart with another network already active. Keep datalinks off. |
| **AW-607** | P1 M2 | [adsb.fi][fi] · Check | Validate its [Ultrafeeder configuration][ultra] on the pinned image, with identity and MLAT prerequisites checked separately. Verify no returned positions enter outbound feeds. |
| **AW-608** | P1 M2 | [adsb.lol datalinks][loldl] · Check by protocol | Route ACARS, VDL2 and HFDL as separate newline-delimited JSON streams over TCP via a verified ACARS Router. Show CC0 contribution terms. Reject unsupported router versions. Test each stream and maintain Airframes delivery in parallel. |
| **AW-609** | P1 M2 | Airframes ATC · existing, Set up | Explain account and channel requirements separately from message sharing. Show channel-level connection and last activity. Signing out or revoking permission stops publication while local listening works. |
| **AW-610** | P2 M3 | [OpenSky][opensky] · Set up | Use account name and a legitimate receiver serial. Preserve it across an upgrade. Verify receiver visibility. Gate [OpenSky MLAT][osmlat] on WGS84 ellipsoid height, with explicit conversion or correct input. |
| **AW-611** | P2 M3 | [Flightradar24][fr] · Set up | Install AW-503 only when supported. Use the [one active feed per key][frkey] rule. Verify claim or station data and a safe transfer. A blank field must never imply successful registration. |
| **AW-612** | P2 M3 | [FlightAware][fa] · Set up | Use AW-504 and guide receiver claiming. Check a stable feeder identity, last contact and a separate native UAT option if supported. |
| **AW-613** | P2 M3 | [ADS-B Exchange][adsbx] · Set up | Verify the current supported client or network-only route and terms. Require receiver identification and a working status check before promotion. Avoid host installation scripts. |
| **AW-614** | P2 M3 | [Ulster Radar aircraft request #146][ulster] · Check candidate | Verify the proposed keyless Beast route and status page with current provider documentation. Treat AIS enrollment as a separate action under AW-627. |
| **AW-615** | P2 M3 | [OGN and OpenSky FLARM][flarm] · Set up | With AW-511, let the owner select OGN reporting and raw OpenSky research sharing independently. Turning either off leaves the other unchanged. |

**Status (December 2026).** AW-602 to AW-607 and AW-610 to AW-614 have routes now, along with the rest of 44 networks: the ADS-B Networks Feeder feeds every Beast network with per-network MLAT and feeder IDs, the networks that need a client have catalog apps, and each network reports connection, MLAT and 24-hour uptime ([ADSB-NETWORKS.md](ADSB-NETWORKS.md)). Not yet proven on a device. AW-608 and AW-615 are not started.

### Marine

Relayed NMEA routes need AW-302. Native XNG AIS and AIS-catcher Community can run independently after the same consent, source and duplicate checks. Prefer one sender per destination. A station’s assigned host and port are part of its identity. A public endpoint copied from another station is never a safe default.

| ID | Stage | Network and setup | Implementation and proof |
|---|---|---|---|
| **AW-620** | P1 M1 | Airframes AIS · existing XNG, confirm station | Verify a vessel report under the chosen AIS station. For other producers validate the Airframes batch format or the pinned Ship Feeder adapter. Prevent simultaneous native and relay copies. |
| **AW-621** | P1 M2 | [Boat Beacon / Pocket Mariner][boat] · Check | Validate its shared UDP destination with the current receiver format. Allow an assigned port override. Count successful local writes and label receipt unknown without independent proof. |
| **AW-622** | P1 M2 | [MarineTraffic][mt] · Set up | Replace both fixed suggestions and the Control preset with the station registration flow. Save the assigned endpoint, explain public station details and link to station statistics. Prove two different accounts keep distinct destinations. |
| **AW-623** | P1 M2 | [AIS-catcher Community][aiscommunity] · Enter key | Offer only to compatible AIS-catcher versions. Protect the sharing UUID, which also authorizes station edits. Confirm station activity and test removal. |
| **AW-624** | P1 M2 | [AISHub][aishub] · Set up | Accept only live raw NMEA from the owner’s receiver. Use issued settings and link to the station view. Keep combined-data API eligibility separate. No imported records pass. |
| **AW-625** | P2 M3 | [VesselFinder][vessel] · Set up | Guide the application and enter the issued host, port and forwarding settings. Verify public station identity. Send through only one selected transport. |
| **AW-626** | P2 M3 | [AISMesh request #184][aismesh] · Enter key candidate | Verify current enrollment and token handling. Test native HTTPS or an isolated relay, never both. Do not offer the route if a credential would appear in arguments, logs or status. |
| **AW-627** | P2 M3 | [Ulster Radar AIS request #146][ulster] · Set up | Confirm station ID and feeder key support in the exact Ship Feeder image. Test wrong key, corrected key and provider evidence while the aircraft route remains unchanged. |

### Space and atmospheric telemetry

| ID | Stage | Network and setup | Implementation and proof |
|---|---|---|---|
| **AW-630** | P1 M2 | [SatNOGS Network][satnogs] · Set up | Explain scheduling, location and uploaded artifacts. Guide account verification, station registration and API key. Keep the station in testing until a scheduled observation appears under the correct ID and the operator completes network review. |
| **AW-631** | P1 M2 | [SondeHub][sonde] · existing, Set up | Choose one uploader per reception path, XNG or auto_rx. Check station details, time, serial, frame ordering and valid fields. Confirm a genuine flight on the network. Duplicate, invalid and replay frames stay local. |
| **AW-632** | P1 M2 | [APRS-IS for sondes][sonde] · existing, Set up | Require the chosen client’s valid identity and authentication. Separate station beaconing from payload reporting. Verify independent disable and no unintended position beacon. |
| **AW-633** | P2 M3 | [SatNOGS DB via gr-satellites][grsat] · Set up | AW-508 supplies decoded telemetry frames with spacecraft identity, callsign, position and UTC. Constrain destinations and spacecraft before enabling broad upstream submission. Never send replay, duplicate observations or weather images. |
| **AW-634** | P2 M3 | [TinyGS][tinygs] · companion candidate | Detect a compatible, separately provisioned LoRa station and link to its observed packets if supported. Clearly label the external hardware. A generic SDR does not qualify as a station. |

## App catalog

A recipe is a tested combination of existing apps. It appears when someone chooses a goal. A new app earns a separate listing only if it adds a useful output, hardware path or network client. Where a bundled feature already works, link directly to it. The first new packages to qualify are Signal K Server and SatNOGS Client. FlightAware and Flightradar24 already appear in [Feeds][feeds], but the catalog lacks their clients. Keep those choices informational until AW-503 and AW-504 are proven.

| ID | Stage · lead | Catalog work and acceptance test |
|---|---|---|
| **AW-501** | P1 M1 · Catalog | Add a compatibility record for every current app. Include tested boards and digests, radio ownership, antenna, resource estimate, dependencies, outputs, launch action, health probe, sharing defaults, maintainer and review date. A stale catalog cannot enable an unsupported runtime feature. |
| **AW-502** | P1 M2 · Catalog + Control | Give every supported listing a result preview, first-use steps, supported inputs, data destinations, resource cost and per-version changes. Show running, available and required versions separately. Test a multi-version upgrade, missing upstream notes, failed pull and rollback with retained settings. Mark unknown changes explicitly. |
| **AW-503** | P2 M3 · Aircraft | Package or integrate fr24feed as a network-only client for AW-611. Verify architecture, distribution terms, supported update path and receiver settings. No second SDR claim. Where packaging is unavailable, give accurate external setup guidance. |
| **AW-504** | P2 M3 · Aircraft | Qualify [PiAware][piaware] for AW-612 using an existing network source. Preserve identity in a managed volume. Reinstall and restore must not silently create duplicate stations. |
| **AW-505** | P1 M2 · Marine | Package [Signal K Server][signalk] as a local consumer of AW-302. Verify live vessel updates and disconnect handling. Start with read-only data access, outbound plugins disabled and no external chart dependency. |
| **AW-506** | P2 M3 · Marine | Offer [Freeboard-SK][freeboard] as an optional Signal K feature. Verify a vessel appears from the local server and explain chart availability, offline limits and attribution. Do not install a second Signal K instance. |
| **AW-507** | P1 M2 · Space | Package [SatNOGS Client][satnogs] with station credentials, supported radios, disk limits, schedule and observation status. Test reservation conflicts, a missed pass and cancellation. Keep rotator support optional. |
| **AW-508** | P2 M3 · Space | Offer [gr-satellites][grsat] for a small validated spacecraft list. Decode a known frame locally, show ID and fields, and prove submission remains off in file and replay modes. |
| **AW-509** | P2 M3 · Space | Qualify [goestools][goestools] only where it improves AW-408. Compare image completeness, resource use and setup on the same supported equipment. Reuse the gallery. Keep one recommendation for each hardware profile. |
| **AW-510** | P2 M3 · Aircraft | Expose [graphs1090][graphs] where bundled. Consider a separate listing only for an otherwise unsupported readsb setup. Verify the charts cover the selected receiver and explain their retention. |
| **AW-511** | P2 M3 · Aircraft | Evaluate a supported [OGN receiver][flarm] for gliders. Verify regional radio settings, permitted packaging and local reception before AW-615. Withhold unsupported binaries and distinguish FLARM from ADS-L and FANET. |
| **AW-512** | P1 M2 · Catalog | Run a repeatable catalog audit on every change and a scheduled monthly check for retired images, changed terms, unavailable endpoints and broken links. Fail new invalid entries, preserve working pins, label unverified functionality and document migrations before removal. |

### Existing app coverage

The following groups account for every current catalog ID. Each reference points to the owner and test above or below. An app showing only logs does not pass a promised structured-output check.

| Catalog IDs | First useful output | Work |
|---|---|---|
| `xng` | Per-radio and per-mode result, gateway status, accurate consent | AW-002, AW-112, AW-601 |
| `readsb`, `ultrafeeder`, `tar1090` | Receiver-specific aircraft and a working map | AW-004, AW-201 |
| `dump978` | Native UAT track and available weather data | AW-202 |
| `acarsdec`, `dumpvdl2`, `dumphfdl`, `acars-router`, `acarshub` | Parsed message and traceable source-to-consumer path | AW-005, AW-203 |
| `rtl-airband` | Channel activity and local playback | AW-205 |
| `plane-watch`, `airplanes-live` | Source health and appropriately scoped network evidence | AW-602, AW-603 |
| `ais-catcher`, `shipfeeder` | Valid vessel and actual NMEA handoff | AW-301, AW-302 |
| `satdump` | Persistent product from a named pass | AW-007, AW-403 |
| `radiosonde-auto-rx` | Timed track and explicit upload result | AW-407, AW-631 |
| `rtl-433` | Preserve current operation through upgrades. Expand after core completion | AW-502, AW-801 |

## How to call the core complete

**Execution sequence.** In M1 the Manager team starts with AW-101 → AW-102 → AW-103. Control builds AW-104 and AW-105 against recorded responses while the three domain owners run AW-201, AW-301 and AW-401. Join the results in AW-111 and AW-112. In M2 the protocol owners extend the proven paths while the same people responsible for each app supply fixtures, status checks and upgrade examples. The release lead owns AW-090, AW-190, AW-290, AW-390 and AW-490.

| ID | Stage · lead | Release test and proposed pass threshold |
|---|---|---|
| **AW-701** | P1 M1 · QA | Build small licensed or synthetic offline fixtures for each supported mode and network adapter. Block external traffic during replay. Include silence, malformed data, wrong keys and clock discontinuities. Compare exact expected entities, counters and emitted records. Every supported path passes. |
| **AW-702** | P1 M1 · QA | Publish a matrix for Pi 4/5 ARM64 and x86-64 first, then check other [documented boards][install] before claiming parity. Cover a single RTL-SDR, dual receivers, Airspy HF+, converter, network-only input, absent radio and a reboot with reordered USB devices. No silent reassignment. |
| **AW-703** | P1 M1 · Design | Test with five first-time operators using a prepared device, compatible antenna and known signal. At least four reach the first correct local result in ten minutes unaided, excluding downloads and time waiting for a pass. All five can tell whether data is shared and turn it off. Record each failed step. |
| **AW-704** | P1 M2 · QA | On each reference architecture run 72 hours with two receivers, multiple destinations, local viewing and a scheduled job. Compare with the same inputs and decoders alone. Target less than 1% extra valid-message loss, no unbounded growth, no duplicate routes and recovery within two minutes after a short WAN outage for continuously active paths. |
| **AW-705** | P1 M2 · Domain leads | Run authorized live pilots at an aircraft site, a coastal or inland AIS site and a satellite-capable site. Capture redacted version, receiver, UTC, local result, route, provider evidence level and stop result. For providers without receipts, pair a controlled receiver test with a live sender check. Never claim remote acceptance without proof. |
| **AW-706** | P1 M2 · Release | Exercise upgrade from the prior stable release and a skipped version, fresh install, offline reboot, restored backup, older Control with newer manager and the reverse. Respect [channel order][channels] and [update procedure][updates], with matched OS and Control versions, cumulative notes and rehearsed rollback. Hold promotion for unexpected sharing, identity loss or false delivery. |
| **AW-707** | P1 M2 · Support | Update first-boot, catalog, account and troubleshooting guides from the tested flows. Reconcile the [account guide][account] with what can be shared when signed out. A trial owner can recover from an occupied radio, quiet channel, wrong key and missed pass using only the displayed steps. |

**Decision rule for AW-290.** The aircraft pilot must show native 1090 and 978, a datalink and local audio, with one working multi-network setup. The marine pilot must show a valid vessel from each AIS engine, a verified local NMEA handoff and an independently stoppable route. The space pilot must produce a real image, a scheduled SatNOGS observation and a correctly attributed satellite communications result. Different sites may supply different bands. Use isolated fixtures for rare events. Never generate a distress event over the air. Keep each mandatory pilot open until its live demonstration passes. The numeric targets are proposed release criteria.

Disabling an unsafe feature is enough for M0 only. By M2 the three pilot outcomes, consent, source integrity, upgrade safety and accurate status are mandatory. If a provider withdraws or hardware proves incompatible, the release lead records evidence against its ID, moves that individual option to P2 and removes its support claim. A mandatory pilot still needs a working equivalent that proves the same outcome. An unanswered application never counts as a working integration. A pending optional provider can move to M3 with its owner and next review date recorded.

## After the core

Existing decoders keep their maintenance and regression coverage. New guided experiences outside aircraft, marine and space start only after AW-290. Rank the pilots by hardware reuse, a visible local result and low setup effort. The hobby catalog stays receive-first. Transmission would require a separate product decision.

| ID | P3 · M4 order | Pilot and exit test |
|---|---|---|
| **AW-801** | 1 · Home weather and sensors | Build on rtl_433. Pair an owner’s temperature or weather sensor, show calibrated history and battery age, then offer explicit local MQTT or Home Assistant output. Ignore unselected neighbors’ devices. |
| **AW-802** | 2 · Amateur weak signals | Expose XNG FT8, FT4 and WSPR where the installed build and clock qualify. Show a local decode, band openings and a reception map. Evaluate PSK Reporter or WSPRnet separately with explicit identity and station consent. |
| **AW-803** | 3 · Broadcast and shortwave listening | Add local AM, FM, RDS and shortwave tuning, favorites and a reception log. A novice can find and revisit a station without disrupting a reserved decoder. |
| **AW-804** | 4 · Amateur packet and mesh | Turn supported APRS, Meshtastic and MeshCore observations into local activity views for the owner’s equipment. Verify privacy filters and no automatic internet rebroadcast. |
| **AW-805** | 5 · Radio science | Start with time-signal monitoring, clock drift and a local spectrum survey. Verify a known reference and a reproducible before/after trace with bounded storage. |
| **AW-806** | 6 · Rail | Evaluate a rail profile for XNG’s supported rail modes, with regional review and a local event count by channel. Keep it out of aircraft statistics. |
| **AW-807** | 7 · Weather radio | Offer a region-aware local weather audio and bulletin monitor. Distinguish replay, expired messages and live broadcasts. Show the latest bulletin and signal quality. |
| **AW-808** | 8 · Receive-only scanning | Evaluate a maintainable regional scanner for permitted public channels. Show scan, hold and resume with a known sample. Keep publication and recording off by default. |

[os]: https://github.com/airframesio/airwaves-os/commit/8e785637d770b39bab41e0cbf47419a8693ed3e1
[control]: https://github.com/airframesio/airwaves-os-control/commit/688a776d3f7da20ab9f01e0f149ec0c305d1768a
[xng]: https://github.com/airframesio/xng/commit/79700f51d9ae0b5a670962f6ef92e4dba3e2fc9a
[stable]: https://github.com/airframesio/airwaves-os/blob/8e785637d770b39bab41e0cbf47419a8693ed3e1/releases/stable.json
[stablecat]: https://github.com/airframesio/airwaves-os/blob/v1.0.77/armbian/userpatches/extensions/airwaves-os/config/catalog.json
[catalog]: https://github.com/airframesio/airwaves-os/blob/8e785637d770b39bab41e0cbf47419a8693ed3e1/armbian/userpatches/extensions/airwaves-os/config/catalog.json
[sdk]: https://github.com/airframesio/airwaves-os/blob/8e785637d770b39bab41e0cbf47419a8693ed3e1/docs/APP-SDK.md
[channels]: https://github.com/airframesio/airwaves-os/blob/8e785637d770b39bab41e0cbf47419a8693ed3e1/AGENTS.md
[install]: https://github.com/airframesio/airwaves-os/blob/8e785637d770b39bab41e0cbf47419a8693ed3e1/docs/GETTING_STARTED.md
[account]: https://github.com/airframesio/airwaves-os/blob/8e785637d770b39bab41e0cbf47419a8693ed3e1/docs/AIRFRAMES.md
[updates]: https://github.com/airframesio/airwaves-os/blob/8e785637d770b39bab41e0cbf47419a8693ed3e1/docs/UPDATES.md
[feedhandler]: https://github.com/airframesio/airwaves-os/blob/8e785637d770b39bab41e0cbf47419a8693ed3e1/containers/airwaves-manager/src/handlers/feeds.rs
[config]: https://github.com/airframesio/airwaves-os/blob/8e785637d770b39bab41e0cbf47419a8693ed3e1/containers/airwaves-manager/src/handlers/config.rs
[gateway]: https://github.com/airframesio/airwaves-os/blob/8e785637d770b39bab41e0cbf47419a8693ed3e1/containers/airwaves-manager/src/xng_gateway.rs
[station]: https://github.com/airframesio/airwaves-os/blob/8e785637d770b39bab41e0cbf47419a8693ed3e1/containers/airwaves-manager/src/xng.rs#L1406-L1445
[tracking]: https://github.com/airframesio/airwaves-os/blob/8e785637d770b39bab41e0cbf47419a8693ed3e1/containers/airwaves-manager/src/handlers/tracking.rs#L200-L331
[pw]: https://github.com/airframesio/airwaves-os/blob/8e785637d770b39bab41e0cbf47419a8693ed3e1/containers/airwaves-manager/src/planewatch.rs
[apl]: https://github.com/airframesio/airwaves-os/blob/8e785637d770b39bab41e0cbf47419a8693ed3e1/containers/airwaves-manager/src/airplaneslive.rs
[location]: https://github.com/airframesio/airwaves-os/blob/8e785637d770b39bab41e0cbf47419a8693ed3e1/containers/airwaves-manager/src/location.rs#L178-L207
[link]: https://github.com/airframesio/airwaves-os/blob/8e785637d770b39bab41e0cbf47419a8693ed3e1/containers/airwaves-manager/src/link.rs#L219-L249
[stats]: https://github.com/airframesio/airwaves-os/blob/8e785637d770b39bab41e0cbf47419a8693ed3e1/containers/airwaves-manager/src/message_stats.rs
[analytics]: https://github.com/airframesio/airwaves-os/blob/8e785637d770b39bab41e0cbf47419a8693ed3e1/containers/airwaves-manager/src/device_analytics.rs
[feeds]: https://github.com/airframesio/airwaves-os-control/blob/688a776d3f7da20ab9f01e0f149ec0c305d1768a/client/src/pages/Feeds.tsx#L198-L286
[connection]: https://github.com/airframesio/airwaves-os-control/blob/688a776d3f7da20ab9f01e0f149ec0c305d1768a/client/src/components/xng/XngConnection.tsx
[stationstep]: https://github.com/airframesio/airwaves-os-control/blob/688a776d3f7da20ab9f01e0f149ec0c305d1768a/client/src/components/xng/XngSteps.tsx#L276-L355
[planner]: https://github.com/airframesio/airwaves-os-control/blob/688a776d3f7da20ab9f01e0f149ec0c305d1768a/client/src/components/setup/setupPlan.ts
[setup]: https://github.com/airframesio/airwaves-os-control/blob/688a776d3f7da20ab9f01e0f149ec0c305d1768a/client/src/components/setup/useGuidedSetup.ts#L117-L135
[map]: https://github.com/airframesio/airwaves-os-control/blob/688a776d3f7da20ab9f01e0f149ec0c305d1768a/client/src/pages/Tracking.tsx#L614-L657
[messages]: https://github.com/airframesio/airwaves-os-control/blob/688a776d3f7da20ab9f01e0f149ec0c305d1768a/client/src/pages/LiveMessages.tsx#L235-L275
[myapps]: https://github.com/airframesio/airwaves-os-control/blob/688a776d3f7da20ab9f01e0f149ec0c305d1768a/client/src/pages/MyApps.tsx
[router]: https://github.com/airframesio/xng/blob/79700f51d9ae0b5a670962f6ef92e4dba3e2fc9a/src/commands/station.rs
[beast]: https://github.com/airframesio/xng/blob/79700f51d9ae0b5a670962f6ef92e4dba3e2fc9a/src/outputs/beast.rs#L15-L109
[runtime]: https://github.com/airframesio/xng/blob/79700f51d9ae0b5a670962f6ef92e4dba3e2fc9a/src/runtime.rs#L1886-L1903
[ingest]: https://github.com/airframesio/xng/blob/79700f51d9ae0b5a670962f6ef92e4dba3e2fc9a/src/outputs/airframes.rs#L1-L25
[dsc]: https://github.com/airframesio/xng/blob/79700f51d9ae0b5a670962f6ef92e4dba3e2fc9a/docs/notes/DSC.md
[hfissue]: https://github.com/airframesio/airwaves-os/issues/170
[ulster]: https://github.com/airframesio/airwaves-os/issues/146
[aismesh]: https://github.com/airframesio/airwaves-os/issues/184
[aisui]: https://github.com/jvde-github/AIS-catcher/blob/v0.71/Source/Services/Ui.cpp#L415
[satbuild]: https://github.com/rpatel3001/docker-satdump/blob/108fe5cf0feb3e792fc5c3e951144a422851265a/.github/workflows/deploy.yml#L34-L55
[satlaunch]: https://github.com/rpatel3001/docker-satdump/blob/108fe5cf0feb3e792fc5c3e951144a422851265a/rootfs/etc/s6-overlay/s6-rc.d/satdump/run
[meteor]: https://db.satnogs.org/satellite/59051/
[dump978]: https://github.com/flightaware/dump978
[acarsrouter]: https://github.com/sdr-enthusiasts/acars_router
[ship]: https://github.com/sdr-enthusiasts/docker-shipfeeder
[signalk]: https://github.com/SignalK/signalk-server
[noaa]: https://www.nesdis.noaa.gov/news/legacy-orbit-noaa-decommissions-the-poes-satellite-constellation
[autotrack]: https://github.com/SatDump/SatDump.Docs/blob/master/autotrack.rst
[apljoin]: https://airplanes.live/how-to-share-data/
[pwjoin]: https://www.plane.watch/getting_started/
[tat]: https://theairtraffic.com/how-to-feed
[lol]: https://www.adsb.lol/docs/get-started/introduction
[fi]: https://github.com/adsbfi/adsb-fi-scripts
[ultra]: https://github.com/sdr-enthusiasts/docker-install/blob/main/sample-docker-compose.yml
[loldl]: https://www.adsb.lol/docs/open-data/aircraft-data-links
[opensky]: https://opensky-network.org/feed/raspberry
[osmlat]: https://opensky-network.org/feed/mlat
[fr]: https://support.fr24.com/support/solutions/articles/3000115335-how-to-share-data-from-piaware-
[frkey]: https://support.fr24.com/support/solutions/articles/3000115340-can-i-use-one-sharing-key-with-more-than-one-feed-
[fa]: https://github.com/flightaware/piaware
[adsbx]: https://www.adsbexchange.com/already-feeding/
[flarm]: https://opensky-network.org/feed/flarm
[boat]: https://pocketmariner.com/ais-ship-tracking/cover-your-area/set-up-and-ais-shore-station/
[mt]: https://support.marinetraffic.com/en/articles/9552981-how-to-add-your-ais-station-and-share-data
[aiscommunity]: https://www.aiscatcher.org/addstation_ac
[aishub]: https://www.aishub.net/join-us
[vessel]: https://stations.vesselfinder.com/become-partner
[satnogs]: https://wiki.satnogs.org/Get_Started
[sonde]: https://github.com/projecthorus/radiosonde_auto_rx
[grsat]: https://gr-satellites.readthedocs.io/en/latest/command_line.html#telemetry-submission
[tinygs]: https://tinygs.com/
[piaware]: https://github.com/sdr-enthusiasts/docker-piaware
[freeboard]: https://github.com/SignalK/freeboard-sk
[goestools]: https://github.com/pietern/goestools
[graphs]: https://github.com/wiedehopf/graphs1090

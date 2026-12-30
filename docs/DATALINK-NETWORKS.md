# Datalink networks

Networks besides Airframes that take ACARS, VDL2 and HFDL. Any of these
decoders can supply them, alone or together: acarsdec, dumpvdl2, dumphfdl,
ACARS Router and xng. The owner picks which decoders send to each network on
the Feeds page; nothing goes to one until they do.

The list is `containers/airwaves-manager/data/datalink-networks.json` (read by
`src/datalink_networks.rs`): each network's name, website, status page, how it
tells feeders apart, what it does with the data, and its endpoint for each
mode.

| Network | ACARS | VDL2 | HFDL |
|---|---|---|---|
| ADSB Italia | UDP `feed.adsbitalia.it:5550` | UDP `feed.adsbitalia.it:5555` | TCP `feed.adsbitalia.it:5556` |

## Decoders other than xng

These decoders can't all send to several places themselves (docker-dumpvdl2
only serves ZeroMQ, docker-acarsdec takes one extra output), so the manager
(`src/datalink_feed.rs`) reads their messages and sends each network a copy.
Turning a network on or off doesn't restart the decoder.

| Decoder | Modes | How the manager reads it |
|---|---|---|
| acarsdec | ACARS | It pushes JSON to `airwaves-manager:5555` (`ACARSDEC_COMMAND_EXTRA`) |
| dumpvdl2 | VDL2 | ZeroMQ, `airwaves-dumpvdl2:5555` |
| dumphfdl | HFDL | It pushes JSON to `airwaves-manager:5555` (`DUMP_HFDL_COMMAND_EXTRA`) |
| ACARS Router | all three | ZeroMQ, `airwaves-acars-router:45550`, `45555` and `45556` |

ACARS Router brings in decoders with no app here, such as vdlm2dec, and
decoders on other computers.

- **Setting.** `preferences.datalink_feeds` in the device config:
  `{"station_id": "XX-KSEA", "networks": {"adsbitalia": ["acarsdec"]}}`,
  written by `PUT /api/v1/datalink-networks/{id}/decoders` with
  `{"decoders": [...], "station_id": "..."}`. Removing an app removes its
  picks.
- **Station ID.** Messages go out as `XX-KSEA-ACARS`, `-VDL2`, `-HFDL`,
  whatever the decoder's own feed ID is, because decoders ship with the same
  default everywhere. Without one set here, xng's is used. Messages from ACARS
  Router keep the ID their own decoder gave them.
- **Twice.** A pick that would send a network the same messages twice is
  refused: ACARS Router plus a decoder it gets messages from, or acarsdec when
  its own output setting already points at the network.
- **Trouble.** Messages wait up to five minutes for a TCP network that can't
  be reached, then are dropped. While the manager restarts, nothing is sent.
- **Adding a decoder.** Add it to `DECODERS` in `src/datalink_feed.rs`.

## xng

- **Setting.** `XNG_DATALINK_NETWORKS` on the xng app lists the networks by id
  (`adsbitalia`). The Feeds page sets it; an id this release doesn't know is
  refused when xng is applied. Sending needs a station ID, because the
  network sees the station by it (`XX-KSEA-ACARS`, `-VDL2`, `-HFDL`, as
  Airframes does).
- **Station file.** For each of those modes that a radio runs, the manager
  writes `[outputs.airframes.<mode>] targets` in xng's station file (xng
  0.37+): Airframes' ingest, then each network's endpoint. Every message goes
  to every target, in the format the mode's decoder writes: acarsdec JSON for
  ACARS, dumpvdl2 JSON for VDL2, dumphfdl JSON (TCP, one object per line)
  for HFDL. Networks that run the acars_router / ACARS Hub ports take these as
  they are.
- **Airframes off.** With Feed Airframes off, the targets hold only the
  networks, `transport = "ports"` keeps xng off the Airframes feed gateway,
  and `XNG_STATION_SYNC=off` keeps it from registering those stations with an
  Airframes account the device is signed in to. Other modes (AIS, sondes,
  Aero, Iridium) stay on the device.
- **Paused radios.** A mode's targets are shared by its radios. If one radio
  is paused for Airframes while another radio on the same mode still feeds
  it, the paused one sends nowhere (it can't skip Airframes alone). If every
  radio on the mode is paused for Airframes, they all send to the networks.
- **Older xng.** An xng image older than 0.37 can't send to other networks.
  It still starts; the Feeds page says to update it.

## Stats

`GET /api/v1/datalink-networks` returns each network with `chosen` and, per
mode, `decoding` (an xng radio runs it), `sending` (the station file sends it
to the network) and `messages_last_hour` (what xng decoded on that mode).
`decoders` on each network lists the other decoders with `chosen` and, per
mode, `sent_last_hour` and any `error`; the top-level `decoders` says which are
installed and `ready`. Delivery can't be read back (UDP has no answer), so each
network's status page is linked for that. The route inventory lists these
routes (adapter `network`, read-only), so a second route from the same radio to
the same network shows as a duplicate.

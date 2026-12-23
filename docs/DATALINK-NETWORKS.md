# Datalink networks

xng sends the ACARS, VDL2 and HFDL messages it decodes to Airframes. It can
send them to other networks too, at the same time or instead. Each network is
a choice the owner makes on the Feeds page; nothing goes to one until they
pick it.

The list is `containers/airwaves-manager/data/datalink-networks.json` (read by
`src/datalink_networks.rs`): each network's name, website, status page, how it
tells feeders apart, what it does with the data, and its endpoint for each
mode.

| Network | ACARS | VDL2 | HFDL |
|---|---|---|---|
| ADSB Italia | UDP `feed.adsbitalia.it:5550` | UDP `feed.adsbitalia.it:5555` | TCP `feed.adsbitalia.it:5556` |

## How it works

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
mode, `decoding` (a radio runs it), `sending` (the station file sends it to
the network) and `messages_last_hour` (what xng decoded on that mode on this
device). Delivery can't be read back (UDP has no answer), so each network's
status page is linked for that. The route inventory lists these routes
(adapter `network`, read-only), so a second route from the same radio to the
same network shows as a duplicate.

## Other decoders

acarsdec, dumpvdl2 and dumphfdl can send to the same endpoints with their own
output settings. The Feeds page only manages xng.

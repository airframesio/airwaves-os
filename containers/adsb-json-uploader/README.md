# Local ADS-B position uploader

This standalone prototype sends selected positions from one isolated readsb
receiver to **one** destination per process. Nothing is enabled by default.
The image is not published or wired into the Airwaves OS catalog. Offline
tests cover the request formats. Device behavior and station acceptance still
need testing with an authorized receiver.

## Before enabling

1. Get the owner's consent for the specific destination and review its current
   terms. Stop the process and remove the corresponding credential if consent
   is withdrawn.
2. Use a dedicated, trusted readsb instance connected to the owner's local
   SDR. Disable network mode, remote inputs, MLAT, imported state and replay.
   Start with a clean decoder output directory. Mount the **directory**
   read-only as `/run/receiver` so atomic replacements stay visible.
3. Mount only the selected network's token file, read-only, owned by UID
   65532 with mode 0400 or 0600. Supply the raw token on one line with an
   optional final LF. Keep it outside the build context, app settings, command
   arguments, environment, support bundles and logs.
4. Start the image with the exact arguments in the table. For two destinations,
   obtain two separate consents and use separate containers, each with only
   its own credential. Run with a read-only root filesystem, no capabilities,
   no host networking and no inbound ports. Restrict outbound HTTPS to the
   chosen provider.

| Registration | Private file | Arguments |
| --- | --- | --- |
| [FlightWatch](https://getflightwatch.com/feed) | `/run/secrets/flightwatch` | `--local-sdr-only --share-with flightwatch` |
| [Voydar](https://www.voydar.com/account/receivers) | `/run/secrets/voydar` | `--local-sdr-only --share-with voydar` |

FlightWatch may redistribute aircraft data to partners. Voydar requires a
fixed public station and acceptance of its ADS-B contributor license. Review
[Voydar's contribution guide](https://www.voydar.com/contribute) before use.
The request formats follow the published [FlightWatch loop](https://getflightwatch.com/feeder-loop.sh)
and [Voydar v3 script](https://www.voydar.com/api/beacon/adsb-feed-v3.sh).
The container runs its own code and downloads no scripts at runtime.

## Provenance and limitations

[readsb JSON](https://github.com/wiedehopf/readsb/blob/dev/README-json.md)
must include fresh `aircraft.json` (10 seconds) and `stats.json` (25 seconds).
The uploader requires local accepted messages and rejects any `total.remote`
section, even one with zero counts. A typical network-enabled Airwaves OS
decoder will therefore be rejected. The manager must verify the SDR and
decoder configuration before offering this integration. JSON cannot attest to
the physical origin of a signal or detect a fabricated file. Never mount an
untrusted directory or a combined feed.

Only recent ICAO ADS-B positions explicitly marked with empty MLAT and TIS-B
field lists are eligible. Anonymous, rebroadcast, remotely tagged and
ambiguous observations are discarded. The output includes observation times,
message counts, position, and selected transponder and signal fields. It
omits station metadata. No traffic is sent without an eligible observation.

The process checks for a new snapshot every five seconds after success.
It discards failed snapshots and backs off on transport errors, rate limits
and server failures. It refuses redirects. Exit 1 indicates a refused upload,
including an invalidated token or changed license. Exit 2 indicates invalid
options or credentials. Avoid automatic restart loops on either error.
An HTTP success alone does not establish that the operator credited a station.

## Local checks

From this directory, run `python3.13 -B -m unittest -v` to exercise the
uploader with synthetic data and mocked HTTPS. No credentials or network
access are required. Build with `docker build -t adsb-json-uploader:local .`.
The image pins the multi-platform Python Alpine manifest by digest.

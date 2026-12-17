# Hardware profiling

Airwaves OS can send anonymous hardware profiles: how loaded the device is,
with which radios and apps. Reports from many devices show which boards
handle which SDRs and decoders, how hot they run and when they run out of
headroom, so the project can recommend hardware.

**It is off by default** and needs no account. The owner turns it on in the
setup wizard ("Help recommend hardware") or under Settings, Privacy, which
opens the Hardware profiling page (`/profiling`).

## What a report holds

One JSON summary per report interval (schema 1):

- `profile_id`: a random UUID made when profiling is turned on. It is not the
  device id and is replaced when the owner deletes the sent reports.
- Hardware: Airwaves version and build board, device-tree or DMI model, OS
  and kernel, architecture, CPU model, cores and maximum MHz, memory and disk
  size, uptime in hours.
- `load`: CPU, memory, 1-minute load and temperature as `{avg, p95, max}`
  over the interval, and the last disk use.
- `throttling`: Raspberry Pi firmware flags since boot (under-voltage,
  frequency capped, throttled, soft temperature limit), where available.
- `sensors` (managers from 1.0.73; null when the device reports none): the
  hardware sensors (`/api/v1/hardware/sensors`) over the interval.
  `temperature_c` is the hottest reading per kind of part (`cpu`, `gpu`,
  `storage`, `board`, `power`, `network`, `other`) as `{avg, p95, max}`;
  `slowest_fan_rpm` the slowest spinning fan as `{avg, p95, max}` and
  `slowest_fan_rpm_min` its lowest value; `warn_percent`, `crit_percent` and
  `under_voltage_percent` the share of sensor samples with a reading past its
  warning or critical limit or in under-voltage; `chips` the sensor driver
  names (`coretemp`, `nvme`, `cpu_thermal`, `it8613`), never chip addresses
  or serials; `source` (`lm-sensors`, `lm-sensors-container`, `sysfs`) and
  `samples`.
- `sdrs`: type, model name, USB vendor:product id and the catalog app it is
  assigned to.
- `apps`: for each catalog app and the manager and gateway: version (image
  tag), the share of samples it was running, CPU and memory `{avg, p95, max}`,
  messages per minute, SDRs assigned.
- `messages_per_minute` `{avg, p95, max}` and `modes` (average messages per
  minute by type: acars, vdl2, ais, ...).

The page shows the exact JSON of the next report (`GET
/api/v1/profiling/preview`), also while profiling is off.

Never sent: hostname, station name or position, SDR serials or user labels,
network addresses, Wi-Fi, feed targets or keys, messages, account data, and
apps that are not in the catalog. The intake does not store the IP address.

## How often

The owner picks the interval: every hour, 6 hours, 12 hours, once a day
(default) or once a week. The manager samples about 720 times per interval,
every 1 to 10 minutes (`sample_seconds`). The first report goes out within an
hour of turning profiling on. Samples live in memory, so a restart starts a
new window; a failed send is retried after 30 minutes.

## Turning it off and deleting

Turning it off stops sampling at once and drops what was collected. "Delete
sent reports" calls `DELETE /hardware-profiles/{profile_id}` and starts a new
profile id (or none while off).

## Linked devices

On a device linked to an Airframes account, the owner can choose "Attach to my
linked device": reports then carry the device token, and the server records
the device id with them. It is off by default.

## Manager API

| Route | |
|---|---|
| `GET /api/v1/profiling` | settings, samples so far, next and last report |
| `PUT /api/v1/profiling` | `{ enabled?, interval_hours?, attach_device? }` |
| `GET /api/v1/profiling/preview` | the next report's JSON |
| `POST /api/v1/profiling/send` | send now (only when on) |
| `POST /api/v1/profiling/forget` | delete sent reports, new profile id |

Settings live in `config.preferences.hardware_profiling`. Reports go to
`$AIRFRAMES_API/hardware-profiles/report` (default
`https://api.airframes.io`), stored in api-server's
`hardware_profile_reports` table.

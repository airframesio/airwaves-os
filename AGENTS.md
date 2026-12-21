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

## App catalog

How to write a catalog entry, native screens (`control_page`), the app's own
web UI (`web_app`) and catalog screenshots: [docs/APP-SDK.md](docs/APP-SDK.md).

## Conventions

- Branch names start with `feature/`, `fix/`, `chore/` or `docs/`, never
  `claude/`.
- US English in all user-facing text.

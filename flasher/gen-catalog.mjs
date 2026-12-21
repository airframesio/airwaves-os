#!/usr/bin/env node
/*
 * Generate flasher/catalog.json — the live catalog the Airwaves OS flasher fetches
 * (DEFAULT_CATALOG_URL = .../airwaves-os/main/flasher/catalog.json). Schema is
 * defined by airwaves-os-flasher (crates/awflash-core/src/model.rs).
 *
 * Run after image publication: node flasher/gen-catalog.mjs
 * Requires gh. Reads public release metadata only, never the images themselves.
 */
import { execFileSync } from 'node:child_process';
import { readFileSync, writeFileSync } from 'node:fs';

const REPO = 'airframesio/airwaves-os';
const output = new URL('./catalog.json', import.meta.url);
const previous = JSON.parse(readFileSync(output, 'utf8'));
const known = new Set(previous.images.map(i => i.id));

// Curated device metadata (only boards we actually ship images for show up — the
// flasher prunes imageless devices). icon/arch/vendor drive the picker UI.
const DEVICES = {
  'liveusb-x86': { name: 'Live USB installer (x86 UEFI)', description: 'Boot a PC from USB to try Airwaves OS or run the interactive installer. Installing to an internal disk is a separate step.', icon: 'x86', arch: 'amd64', vendor: 'PC / x86', tags: ['installer'] },
  rpi4b:            { name: 'Raspberry Pi 3 / 4', description: '64-bit Rpi4b image for Pi 3 and 4. Does not support Pi 5, 500 or CM5.', icon: 'rpi',     arch: 'arm64', vendor: 'Raspberry Pi', tags: ['supported', 'popular'] },
  'uefi-x86':       { name: 'PC / Mini-PC (x86 UEFI)', description: 'Any 64-bit UEFI PC or mini-PC.',                 icon: 'x86',     arch: 'amd64', vendor: 'PC / x86',     tags: ['supported', 'popular'] },
  'rock-5b':        { name: 'Radxa ROCK 5B',      description: 'High-performance RK3588 board for demanding multi-band stations.', icon: 'rock', arch: 'arm64', vendor: 'Radxa', tags: ['supported'] },
  'rock-5a':        { name: 'Radxa ROCK 5A',      description: 'Compact RK3588S board; a strong-value feeder.',       icon: 'rock',    arch: 'arm64', vendor: 'Radxa',        tags: ['supported'] },
  orangepi5:        { name: 'Orange Pi 5',        description: 'Compact RK3588S board, a strong-value feeder.',       icon: 'orangepi',arch: 'arm64', vendor: 'Orange Pi',    tags: ['supported'] },
  'orangepi5-plus': { name: 'Orange Pi 5 Plus',   description: 'RK3588 board with dual 2.5GbE for multi-feed stations.', icon: 'orangepi', arch: 'arm64', vendor: 'Orange Pi', tags: ['supported'] },
  // Tier 2
  'rock-5c':        { name: 'Radxa ROCK 5C',      description: 'RK3588S2 board, compact and efficient.',             icon: 'rock',    arch: 'arm64', vendor: 'Radxa',          tags: ['supported'] },
  'rock-5b-plus':   { name: 'Radxa ROCK 5B Plus', description: 'RK3588 board with onboard eMMC and PoE option.',      icon: 'rock',    arch: 'arm64', vendor: 'Radxa',          tags: ['supported'] },
  nanopct6:         { name: 'FriendlyELEC NanoPC-T6', description: 'RK3588 board with dual 2.5GbE and M.2.',          icon: 'sbc',     arch: 'arm64', vendor: 'FriendlyELEC',   tags: ['supported'] },
  'nanopi-r6s':     { name: 'FriendlyELEC NanoPi R6S', description: 'RK3588S router/feeder with dual 2.5GbE + GbE.',  icon: 'sbc',     arch: 'arm64', vendor: 'FriendlyELEC',   tags: ['supported'] },
  odroidn2:         { name: 'Hardkernel Odroid N2/N2+', description: 'Amlogic S922X board, a long-time favourite.',   icon: 'sbc',     arch: 'arm64', vendor: 'Hardkernel',     tags: ['supported'] },
  odroidc4:         { name: 'Hardkernel Odroid C4', description: 'Amlogic S905X3 board, low-cost and efficient.',     icon: 'sbc',     arch: 'arm64', vendor: 'Hardkernel',     tags: ['supported'] },
  orangepizero3:    { name: 'Orange Pi Zero 3',   description: 'Tiny, inexpensive Allwinner H618 feeder.',            icon: 'orangepi',arch: 'arm64', vendor: 'Orange Pi',      tags: ['supported'] },
  'orangepi3-lts':  { name: 'Orange Pi 3 LTS',    description: 'Allwinner H6 board with Wi-Fi and eMMC.',             icon: 'orangepi',arch: 'arm64', vendor: 'Orange Pi',      tags: ['supported'] },
  lepotato:         { name: 'Libre Computer Le Potato', description: 'Amlogic S905X board, very low cost.',           icon: 'sbc',     arch: 'arm64', vendor: 'Libre Computer', tags: ['supported'] },
  'khadas-vim3':    { name: 'Khadas VIM3',        description: 'Amlogic A311D board with NPU and eMMC.',              icon: 'sbc',     arch: 'arm64', vendor: 'Khadas',         tags: ['supported'] },
  // Tier 3
  'rock-5t':        { name: 'Radxa ROCK 5T',      description: 'RK3588 board with dual 2.5GbE.',                      icon: 'rock',    arch: 'arm64', vendor: 'Radxa',          tags: ['supported'] },
  'orangepi5-max':  { name: 'Orange Pi 5 Max',    description: 'Top-end RK3588 board with 2.5GbE.',                   icon: 'orangepi',arch: 'arm64', vendor: 'Orange Pi',      tags: ['supported'] },
  orangepi3b:       { name: 'Orange Pi 3B',       description: 'RK3566 board, a strong-value feeder.',                icon: 'orangepi',arch: 'arm64', vendor: 'Orange Pi',      tags: ['supported'] },
  'radxa-zero3':    { name: 'Radxa ZERO 3W',      description: 'Tiny RK3566 board, Pi-Zero form factor.',             icon: 'rock',    arch: 'arm64', vendor: 'Radxa',          tags: ['supported'] },
  'rock-3a':        { name: 'Radxa ROCK 3A',      description: 'RK3568 board with M.2 and GbE.',                      icon: 'rock',    arch: 'arm64', vendor: 'Radxa',          tags: ['supported'] },
  odroidm1:         { name: 'Hardkernel Odroid M1', description: 'RK3568 board with NVMe and eMMC.',                  icon: 'sbc',     arch: 'arm64', vendor: 'Hardkernel',     tags: ['supported'] },
  odroidc2:         { name: 'Hardkernel Odroid C2', description: 'Classic Amlogic S905 board.',                       icon: 'sbc',     arch: 'arm64', vendor: 'Hardkernel',     tags: ['supported'] },
  orangepizero2w:   { name: 'Orange Pi Zero 2W',  description: 'Tiny Allwinner H618 board, Pi-Zero form factor.',     icon: 'orangepi',arch: 'arm64', vendor: 'Orange Pi',      tags: ['supported'] },
  'nanopi-r4s':     { name: 'FriendlyELEC NanoPi R4S', description: 'RK3399 router/feeder with dual GbE.',           icon: 'sbc',     arch: 'arm64', vendor: 'FriendlyELEC',   tags: ['supported'] },
  'orangepi4-lts':  { name: 'Orange Pi 4 LTS',    description: 'RK3399 board with Wi-Fi and eMMC.',                   icon: 'orangepi',arch: 'arm64', vendor: 'Orange Pi',      tags: ['supported'] },
  // Tier 4
  'nanopct6-lts':   { name: 'FriendlyELEC NanoPC-T6 LTS', description: 'Flagship RK3588 board: up to 32GB RAM, dual 2.5GbE, M.2 NVMe and USB3. A powerful multi-SDR feeder host.', icon: 'sbc', arch: 'arm64', vendor: 'FriendlyELEC', tags: ['supported'] },
  'nanopi-m6':      { name: 'FriendlyELEC NanoPi M6', description: 'Pi-form-factor RK3588S board with 2.5GbE, M.2 and USB3. Low-cost high-performance feeder.', icon: 'sbc', arch: 'arm64', vendor: 'FriendlyELEC', tags: ['supported'] },
  orangepi5pro:     { name: 'Orange Pi 5 Pro',    description: 'Refined RK3588S board, up to 32GB RAM with M.2 NVMe, USB3 and Wi-Fi. Excellent multi-dongle feeder.', icon: 'orangepi', arch: 'arm64', vendor: 'Orange Pi', tags: ['supported'] },
  'rockpi-4b':      { name: 'Radxa ROCK Pi 4B',   description: 'Classic RK3399 board with true USB 3.0, GbE and Wi-Fi/BT. A perennial favourite ADS-B/SDR feeder.', icon: 'rock', arch: 'arm64', vendor: 'Radxa', tags: ['supported'] },
  rockpro64:        { name: 'Pine64 RockPro64',   description: 'RK3399 workhorse with USB 3.0, GbE and a PCIe x4 slot. Plenty of clean USB3 bandwidth for multi-dongle feeds.', icon: 'sbc', arch: 'arm64', vendor: 'Pine64', tags: ['supported'] },
  'nanopi-r5s':     { name: 'FriendlyELEC NanoPi R5S', description: 'Fanless RK3568 mini box with dual 2.5GbE + GbE. Low-power always-on feeder host.', icon: 'sbc', arch: 'arm64', vendor: 'FriendlyELEC', tags: ['supported'] },
  'nanopi-r2s':     { name: 'FriendlyELEC NanoPi R2S', description: 'Tiny RK3328 router board with GbE + USB3 GbE. Inexpensive headless always-on feeder.', icon: 'sbc', arch: 'arm64', vendor: 'FriendlyELEC', tags: ['supported'] },
  orangepizero2:    { name: 'Orange Pi Zero 2',   description: 'Tiny, cheap Allwinner H616 board with GbE. The budget single-dongle ADS-B/ACARS feeder.', icon: 'orangepi', arch: 'arm64', vendor: 'Orange Pi', tags: ['supported'] },
  'khadas-vim3l':   { name: 'Khadas VIM3L',       description: 'Fanless Amlogic S905D3 board with GbE, M.2 and USB3. Low-cost feeder with first-class mainline support.', icon: 'sbc', arch: 'arm64', vendor: 'Khadas', tags: ['supported'] },
  bananapim5:       { name: 'Banana Pi M5',       description: 'Amlogic S905X3 board with GbE and 4x USB3. Cheap, widely-stocked Pi-alternative feeder.', icon: 'sbc', arch: 'arm64', vendor: 'Banana Pi', tags: ['supported'] },
};
const SHORT = {
  'liveusb-x86': 'Live USB installer · x86 UEFI',
  rpi4b: 'Raspberry Pi', 'uefi-x86': 'x86 UEFI', 'rock-5b': 'ROCK 5B', 'rock-5a': 'ROCK 5A', orangepi5: 'Orange Pi 5', 'orangepi5-plus': 'Orange Pi 5 Plus',
  'rock-5c': 'ROCK 5C', 'rock-5b-plus': 'ROCK 5B+', nanopct6: 'NanoPC-T6', 'nanopi-r6s': 'NanoPi R6S', odroidn2: 'Odroid N2', odroidc4: 'Odroid C4',
  orangepizero3: 'Orange Pi Zero 3', 'orangepi3-lts': 'Orange Pi 3 LTS', lepotato: 'Le Potato', 'khadas-vim3': 'Khadas VIM3',
  'rock-5t': 'ROCK 5T', 'orangepi5-max': 'Orange Pi 5 Max', orangepi3b: 'Orange Pi 3B', 'radxa-zero3': 'Radxa ZERO 3W', 'rock-3a': 'ROCK 3A',
  odroidm1: 'Odroid M1', odroidc2: 'Odroid C2', orangepizero2w: 'Orange Pi Zero 2W', 'nanopi-r4s': 'NanoPi R4S', 'orangepi4-lts': 'Orange Pi 4 LTS',
  'nanopct6-lts': 'NanoPC-T6 LTS', 'nanopi-m6': 'NanoPi M6', orangepi5pro: 'Orange Pi 5 Pro', 'rockpi-4b': 'ROCK Pi 4B', rockpro64: 'RockPro64',
  'nanopi-r5s': 'NanoPi R5S', 'nanopi-r2s': 'NanoPi R2S', orangepizero2: 'Orange Pi Zero 2', 'khadas-vim3l': 'Khadas VIM3L', bananapim5: 'Banana Pi M5',
};
const CODENAME = 'Sideband';
// Keep the response small even when a release has many other assets. Uploaded
// image digests are for the compressed .img.xz, not the decompressed disk.
const rows = execFileSync('gh', [
  'api', '--paginate', `repos/${REPO}/releases?per_page=100`,
  '--jq', `.[] | select(.draft == false and .published_at != null) |
    {tag: .tag_name, prerelease, published_at,
     hasManifest: ([.assets[] | select(.state == "uploaded" and .size > 0) | .name] |
       (index("SHA256SUMS") != null and index("SHA256SUMS.minisig") != null)),
     assets: [.assets[] | select(.state == "uploaded" and (.name | endswith(".img.xz"))) |
       {name, size, digest, browser_download_url}]} | select(.assets | length > 0)`,
], { encoding: 'utf8', maxBuffer: 8 * 1024 * 1024 });
const releases = rows.trim().split('\n').filter(Boolean).map(line => JSON.parse(line));

const images = [];
const ids = new Set();
const usedDevices = new Set();
for (const rel of releases) {
  const match = /^v?([0-9]+\.[0-9]+\.[0-9]+)(?:-(dev|beta))?$/.exec(rel.tag);
  if (!match) continue;
  const [, version, suffix] = match;
  const channel = suffix || (rel.prerelease ? 'beta' : 'stable');
  const [major, minor, patch] = version.split('.').map(Number);
  if (major < 1 || major >= 20) continue;
  if (channel !== 'dev' && major === 1 && minor === 0 && patch < 37) continue;

  for (const a of rel.assets) {
    // Keep the bootable PC installer distinct from direct-to-disk images.
    const live = /^Airwaves_OS_LiveUSB_([0-9.]+)(?:-([a-z0-9]+))?_x86_UEFI_[a-z0-9-]+\.img\.xz$/i.exec(a.name);
    const asset = /^Airwaves_OS_([0-9.]+)(?:-[a-z0-9]+)?_([a-z0-9-]+)_.+\.img\.xz$/i.exec(a.name);
    if ((live ?? asset)?.[1] !== version) continue;
    if (live && ['dev', 'beta'].includes(live[2]) && live[2] !== channel) continue;
    const device = live ? 'liveusb-x86' : asset[2].toLowerCase();
    if (live && major === 1 && minor === 0 && patch < 41) continue;
    if (!Object.hasOwn(DEVICES, device)) continue;
    const id = `${device}-${channel}-${version}`;
    // A tag may still be uploading, or lack signing credentials. Do not
    // let it block later signed tags. Recheck existing URLs even on old tags.
    if (!rel.hasManifest && !known.has(id)) {
      console.warn(`Waiting for signed checksums: ${id}`);
      continue;
    }
    if (ids.has(id)) throw new Error(`Ambiguous board image: ${id}`);
    const digest = /^sha256:([0-9a-f]{64})$/i.exec(a.digest);
    if (!digest || !(a.size > 0) || a.browser_download_url !==
        `https://github.com/${REPO}/releases/download/${rel.tag}/${a.name}`) {
      throw new Error(`Incomplete release asset metadata for ${a.name}`);
    }
    ids.add(id);
    usedDevices.add(device);
    images.push({
      id, device, channel, osVersion: version,
      codename: CODENAME,
      name: `Airwaves OS ${version} (${SHORT[device] ?? device})`,
      released: rel.published_at.slice(0, 10),
      notesUrl: `https://github.com/${REPO}/releases/tag/${rel.tag}`,
      url: a.browser_download_url,
      compression: 'xz',
      downloadSize: a.size,
      downloadSha256: digest[1],
      // Live media only needs to fit the expanded image, checked before erasing.
      minStorageBytes: live ? a.size : 14 * 1024 ** 3,
    });
  }
}

// Never overwrite the catalog on a partial API response or an unexplained
// replacement. Inspect intended removals or replacements before regenerating.
for (const old of previous.images) {
  const found = images.find(i => i.id === old.id);
  if (!found || found.url !== old.url || (old.downloadSha256 && old.downloadSha256 !== found.downloadSha256)) {
    throw new Error(`Missing or changed image: ${old.id}`);
  }
}
if (!images.length) throw new Error('No eligible board images');

// mark newest per device+channel
const cmp = (a, b) => a.split('.').map(Number).reduce((acc, n, i) => acc || n - b.split('.').map(Number)[i], 0);
images.sort((a, b) => cmp(b.osVersion, a.osVersion) || a.id.localeCompare(b.id));
for (const img of images) {
  const peers = images.filter((x) => x.device === img.device && x.channel === img.channel);
  img.latest = peers.every((p) => cmp(img.osVersion, p.osVersion) >= 0);
}

const devices = [...usedDevices].sort().map((id) => ({ id, ...DEVICES[id] }));
devices.sort((a, b) => a.name.localeCompare(b.name));

const catalog = {
  schema: 1,
  name: 'Airwaves OS',
  updated: new Date().toISOString().replace(/\.\d+Z$/, 'Z'),
  channels: ['stable', 'beta', 'dev'],
  devices,
  images,
  source: 'remote',
};
// A no-op refresh should not change the file just to update the timestamp.
if (JSON.stringify({ ...catalog, updated: previous.updated }) !== JSON.stringify(previous)) {
  writeFileSync(output, JSON.stringify(catalog, null, 2) + '\n');
}
console.log(`flasher/catalog.json: ${devices.length} devices, ${images.length} images`);

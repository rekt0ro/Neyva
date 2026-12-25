<p align="center">
  <img src="data/icons/io.github.rekt0ro.Neyva.svg" width="104" alt="Neyva icon">
</p>

<h1 align="center">Neyva</h1>

<p align="center">
  A native music player for Linux.
</p>

<p align="center">
  Built with Rust, GTK4, and libadwaita.
</p>

<p align="center">
  <img alt="License" src="https://img.shields.io/badge/License-GPL--3.0-blue">
  <img alt="Version" src="https://img.shields.io/github/v/release/rekt0ro/Neyva?label=Version&display_name=tag&include_prereleases&color=green">
  <img alt="Rust" src="https://img.shields.io/badge/Rust-orange">
  <img alt="GTK4" src="https://img.shields.io/badge/GTK4-Libadwaita-4a86cf">
  <img alt="Platform" src="https://img.shields.io/badge/Platform-Linux%20x86_64-lightgrey">
</p>

<table>
  <tr>
    <td rowspan="2" width="68%">
      <img src="docs/Screenshot%20From%202026-12-11%2023-44-29.png" width="100%" alt="Neyva main interface">
    </td>
    <td width="32%">
      <img src="docs/Screenshot%20From%202026-12-11%2023-45-33.png" width="100%" alt="Neyva interface">
    </td>
  </tr>
  <tr>
    <td>
      <img src="docs/Screenshot%20From%202026-12-11%2023-46-01.png" width="100%" alt="Neyva interface">
    </td>
  </tr>
</table>

## Overview

Neyva is a desktop music player for managing and playing local music collections. It combines library browsing, playback controls, audio inspection, metadata features, and Linux desktop integration in a native GTK interface.

## Features

### Music library

- Browse albums, artists, genres, and playlists.
- Search and manage favorites.
- Monitor watched folders for library changes.

### Playback

- Persistent playback queue.
- Shuffle and repeat.
- Waveform-based seeking.
- Spectrum visualizer.
- Optional trailing-silence skipping.

### Audio output

- PipeWire output by default.
- Optional ALSA Direct output.
- Native PCM mode that bypasses Neyva's DSP and software volume controls.

### Audio analysis

Identify potential audio-file quality issues, including:

- Suspected lossy transcodes.
- Upsampling.
- Bandwidth limitations.
- Padded bit depth.

### Metadata

- Album cover artwork.
- Artist portraits.
- Synchronized lyrics.
- Fingerprint-based track identification.

### Linux desktop integration

- MPRIS media controls.
- Global keyboard shortcuts.
- Desktop notifications.
- System, light, and dark appearance modes.

## Installation

Download the package for your distribution from the [latest release](https://github.com/rekt0ro/Neyva/releases/latest).

| Package | Supported distributions |
|---|---|
| `.deb` | Ubuntu 26.04+, Debian 14 |
| `.rpm` | Fedora 44+ |
| `.tar.gz` | x86_64 Linux distributions |

## Build from source

### Requirements

| Component | Requirement |
|---|---|
| Toolchain | Rust, C/C++, `make`, `pkg-config`, Clang, `libclang` |
| GTK | GTK 4.22+ |
| libadwaita | 1.9+ |
| Pango | 1.56+ |
| Graphics | GdkPixbuf development files |
| Database | SQLite with FTS5 support |
| Audio | PipeWire 0.3.50+ and SPA development files |

### Build and run

```bash
git clone https://github.com/rekt0ro/Neyva.git
cd Neyva
cargo run --release
```

### ALSA Direct

ALSA Direct is an optional build feature. Install the ALSA development files first:

- Fedora: `alsa-lib-devel`
- Debian/Ubuntu: `libasound2-dev`

Then build with:

```bash
cargo run --release --features alsa-direct
```

## License

Neyva is licensed under **GPL-3.0-only**.

Bundled Adwaita Sans fonts and symbolic icons retain their respective upstream licenses:

- Adwaita Sans: SIL OFL 1.1
- Symbolic icons: LGPL 3.0 or CC BY-SA 3.0 US

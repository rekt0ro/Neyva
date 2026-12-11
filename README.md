<p align="center">
  <img src="data/icons/io.github.rekt0ro.Neyva.svg" width="96" alt="Neyva icon">
</p>

<h1 align="center">Neyva</h1>

<p align="center">
  A Linux music player built with Rust, GTK4 and libadwaita.
</p>

<p align="center">
  <img alt="License" src="https://img.shields.io/badge/License-GPL--3.0-blue">
  <img alt="Version" src="https://img.shields.io/badge/Version-1.0.3-blue">
  <img alt="Rust" src="https://img.shields.io/badge/Rust-1.92%2B-orange">
  <img alt="GTK4" src="https://img.shields.io/badge/GTK4-Libadwaita-4a86cf">
  <img alt="Platform" src="https://img.shields.io/badge/Platform-Linux%20x86_64-lightgrey">
</p>

<table>
  <tr>
    <td rowspan="2" width="68%">
      <img src="docs/Screenshot From 2026-12-11 23-44-29.png" width="100%" alt="Neyva main screenshot">
    </td>
    <td width="32%">
      <img src="docs/Screenshot From 2026-12-11 23-45-33.png" width="100%" alt="Neyva screenshot 2">
    </td>
  </tr>
  <tr>
    <td>
      <img src="docs/Screenshot From 2026-12-11 23-46-01.png" width="100%" alt="Neyva screenshot 3">
    </td>
  </tr>
</table>

## Features

- **Library:** Organize local tracks by album, artist, genre, and playlist. Includes search, favorites, and watched folders.
- **Audio:** PipeWire output by default, with optional ALSA Direct. Native PCM bypasses Neyva’s DSP and software volume.
- **Playback:** Persistent queue, shuffle and repeat, waveform seeking, spectrum visualizer, and optional trailing-silence skipping.
- **Audio inspection:** Flags suspected lossy transcodes, upsampling, bandwidth cuts, and padded bit depth.
- **Metadata:** Cover art, artist portraits, synced lyrics, and fingerprint-based track identification.
- **Desktop:** MPRIS, global shortcuts, notifications, and system, light, and dark appearance.

## Installation

Download a package from the [latest release](https://github.com/rekt0ro/Neyva/releases/latest).

| Package | Compatible systems |
|---|---|
| `.deb` | Ubuntu 26.04+, Debian 14 |
| `.rpm` | Fedora 44+ |
| `.tar.gz` | x86_64 Linux distributions |

The `.tar.gz` requires glibc 2.43+, GTK 4.22+, libadwaita 1.9+, Pango 1.56+, PipeWire 0.3.50+, SQLite 3, and ALSA (`libasound.so.2`). It uses system libraries and does not bundle them.

## Build from source

Requirements: Rust 1.92+, a C/C++ toolchain, `make`, `pkg-config`, Clang/libclang, GTK 4.22+, libadwaita 1.9+, Pango 1.56+, GdkPixbuf development files, SQLite with FTS5, and PipeWire 0.3.50+ with SPA development files.

```bash
git clone https://github.com/rekt0ro/Neyva.git
cd Neyva
cargo run --release
```

For ALSA Direct, install the ALSA development files (`alsa-lib-devel` on Fedora or `libasound2-dev` on Debian/Ubuntu) and run:

```bash
cargo run --release --features alsa-direct
```

## License

Neyva is licensed under **GPL-3.0-only**. Bundled Adwaita Sans fonts and symbolic icons retain their upstream licenses: SIL OFL 1.1 and LGPL 3.0 or CC BY-SA 3.0 US, respectively.

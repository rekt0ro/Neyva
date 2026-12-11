# Vendored ALSA Rust wrapper

This directory contains `alsa-rs` version `0.12.1`, copied from upstream tag
`v0.12.1` at commit `4a71be723df1b5f46b644180513db1df2f448973`.

Upstream: https://github.com/diwic/alsa-rs

Local change: `src/pcm.rs` adds the safe `HwParams::get_sbits()` wrapper for
ALSA's `snd_pcm_hw_params_get_sbits()`. It exposes the significant sample
resolution reported by the selected hardware configuration without exposing
or reinterpreting private ALSA pointers. All other vendored source and license
files are unchanged from the upstream commit.

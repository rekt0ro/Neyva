# Vendored ALSA Rust wrapper

This directory contains `alsa-rs` version `0.12.1`, copied from upstream tag
`v0.12.1` at commit `4a71be723df1b5f46b644180513db1df2f448973`.

Upstream: https://github.com/diwic/alsa-rs

Local changes:
- `src/pcm.rs` adds the safe `HwParams::get_sbits()` wrapper for ALSA's
  `snd_pcm_hw_params_get_sbits()`.
- `src/error.rs` adds a shared checked-pointer conversion. The sequencer
  wrappers now store C-allocated handles as `NonNull`, reject successful
  allocation/open calls that return null, and reject a null event pointer
  from `snd_seq_event_input()`.
- `src/pcm.rs` validates both the mmap channel-area pointer and its sample
  buffer address before dereferencing or constructing a Rust slice. Invalid
  successful outputs are returned as `EFAULT`; a zero-frame mmap commit
  releases the ALSA access reservation on these error paths.

These guards preserve the upstream APIs and normal ALSA behavior while
preventing malformed or inconsistent C pointer outputs from becoming Rust
references or slices.

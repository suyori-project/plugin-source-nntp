# Suyori NNTP Usenet Source Plugin

> **Status: Pre-alpha NZB parser & `STAT` prober only — paused pending Milestone 1.** Cannot deliver playback yet. Follow progress on the [Suyori Roadmap](https://github.com/orgs/suyori-project/projects/1).

Protocol-generic NNTP-over-TLS source plugin for [Suyori](https://github.com/suyori-project), licensed under `AGPL-3.0-or-later`.

## Current Implementation Reality

- **Implemented:** Pure-Rust NZB 1.1 XML parsing (`src/nzb.rs`), strict video/episode selection (no `.par2` or unmatched largest-file fallback), and async NNTP `AUTHINFO`/`STAT` availability probing (`CheckAvailability`).
- **Not yet implemented:** NNTP `BODY`/`ARTICLE` retrieval, yEnc decoding, archive extraction, and HTTP byte-range stream serving. `ResolveStream` intentionally fails closed with `UNIMPLEMENTED` and `supports_byte_range_stream` is `false` until real streaming exists.

## Building and Testing

```bash
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace --locked
```

# Suyori NNTP Usenet Source Plugin

> Pre-alpha. NZB parsing and article probes are available. [Playback work is tracked in #3](https://github.com/suyori-project/plugin-source-nntp/issues/3).


Protocol-generic NNTP-over-TLS source plugin for [Suyori](https://github.com/suyori-project), licensed under `AGPL-3.0-or-later`.

## Capabilities

`CheckAvailability` probes sampled articles using NNTP `STAT`. A successful probe can return matching file metadata. Playback remains unavailable until the source can retrieve, decode and serve the articles. `ResolveStream` and `PrewarmCandidate` return `UNIMPLEMENTED` for valid requests. The source advertises neither byte-range streaming nor prewarming.

## Building and Testing

```bash
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace --locked
```

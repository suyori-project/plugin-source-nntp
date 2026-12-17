# Suyori NNTP Usenet Source Plugin

Protocol-generic NNTP-over-TLS streaming source plugin for [Suyori](https://github.com/suyori-project), licensed under `AGPL-3.0-or-later`.

`suyori-plugin-source-nntp` implements `suyori.plugin.v1.PluginService` and `suyori.plugin.v1.SourcePluginService` for `RELEASE_PROTOCOL_USENET_NZB` candidates. It includes a pure-Rust NZB XML parser, an async NNTP client using `rustls` and `webpki-roots` (default port `563`), article availability probing via `STAT`, and on-demand byte-range stream session resolution.

## Configuration

| Environment Variable | Required | Default | Description |
| --- | --- | --- | --- |
| `SUYORI_LISTEN_ADDR` | No | `0.0.0.0:8081` | ConnectRPC listen address |
| `SUYORI_NNTP_HOST` | No | — | Upstream NNTP server hostname |
| `SUYORI_NNTP_PORT` | No | `563` | Upstream NNTP server port |
| `SUYORI_NNTP_TLS` | No | `true` | Connect using TLS (`rustls` + `webpki-roots`) |
| `SUYORI_NNTP_USERNAME` | No | — | NNTP `AUTHINFO USER` username |
| `SUYORI_NNTP_USER_FILE` | No | — | `file://` path to NNTP username |
| `SUYORI_NNTP_PASSWORD_FILE` | No | — | `file://` path to NNTP `AUTHINFO PASS` secret |
| `SUYORI_NNTP_STREAM_BASE_URL` | No | `http://127.0.0.1:8081/streams` | Base URL advertised in resolved stream descriptors |
| `SUYORI_NNTP_TIMEOUT_SECS` | No | `15` | NNTP connect and command timeout in seconds |
| `SUYORI_NNTP_SESSION_TTL_SECS` | No | `3600` | Stream session lifetime in seconds |

## Related Documentation

- Operator setup and plugin architecture: [`suyori-project/docs`](https://github.com/suyori-project/docs)
- Plugin wire contracts (`source.proto`, `plugin.proto`): [`suyori-project/contracts`](https://github.com/suyori-project/contracts)
- Contribution guidelines: [`CONTRIBUTING.md`](https://github.com/suyori-project/.github/blob/main/CONTRIBUTING.md)

## Building and Testing

```bash
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace --locked
```

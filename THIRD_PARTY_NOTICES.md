# Third-Party Notices

`suyori-project/plugin-source-nntp` is licensed under `AGPL-3.0-or-later`.

Key upstream dependencies (audited via `deny.toml` and `cargo-deny` in CI):
- `suyori-contracts`, `suyori-plugin-sdk` (`MIT OR Apache-2.0`) — Suyori ConnectRPC v1 contracts and plugin runtime SDK
- `quick-xml` (`MIT`) — Pure-Rust NZB XML parser
- `rustls`, `tokio-rustls` (`Apache-2.0 OR ISC OR MIT`) — Pure-Rust TLS transport
- `webpki-roots` (`CDLA-Permissive-2.0`) — Mozilla CA root certificates for TLS verification
- `tokio`, `tracing`, `tracing-subscriber` (`MIT`) — Async runtime and structured logging
- `thiserror`, `url`, `uuid` (`MIT OR Apache-2.0`) — Typed errors, URL validation, and session IDs

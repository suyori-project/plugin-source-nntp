# Repository Instructions (`plugin-source-nntp`)

## Scope
Official public Suyori `PLUGIN_CATEGORY_SOURCE` plugin (`AGPL-3.0-or-later`) for protocol-generic NNTP-over-TLS (`RELEASE_PROTOCOL_USENET_NZB`).

## Architectural Rules
- Thin mediator only: parse NZB documents, probe article availability via NNTP (`AUTHINFO USER/PASS`, `STAT`, `QUIT`), and resolve stream session descriptors via `suyori.plugin.v1.SourcePluginService`. Core owns ranking and playback negotiation.
- Keep `#![forbid(unsafe_code)]` and `#![warn(missing_docs)]` on `src/lib.rs`, with zero `.unwrap()` or `.expect()` in production paths.
- Use `rustls`, `tokio-rustls`, and `webpki-roots` (never OpenSSL) for NNTP-over-TLS (port 563 default).
- Read NNTP credentials strictly from `file://` paths via `suyori_plugin_sdk::read_secret_file` and `SecretString`; never log or expose credentials.
- Remain strictly protocol-generic; never reference private repositories, unofficial indexers/sites, or commercial debrid providers.

## Validation
Run `cargo fmt --all -- --check`, `cargo clippy --workspace --all-targets -- -D warnings`, `cargo test --workspace --locked`, and `cargo-deny check`. Sign commits with `git commit -S`.

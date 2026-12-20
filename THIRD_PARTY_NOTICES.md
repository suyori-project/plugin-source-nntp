# Third-party notices

`suyori-plugin-source-nntp` is licensed under `AGPL-3.0-or-later`. [Cargo.lock](Cargo.lock) records the exact dependency versions. [deny.toml](deny.toml) defines license and advisory checks.

| Dependencies | SPDX license |
| --- | --- |
| `suyori-contracts`, `suyori-plugin-sdk` | `MIT OR Apache-2.0` |
| `aws-lc-rs` | `ISC AND (Apache-2.0 OR ISC)` |
| `rustls` | `Apache-2.0 OR ISC OR MIT` |
| `webpki-roots` | `CDLA-Permissive-2.0` |
| `bytes`, `quick-xml`, `tokio`, `tokio-util`, `tracing`, `tracing-subscriber` | `MIT` |
| `base64`, `crc32fast`, `futures-util`, `http`, `thiserror`, `tokio-rustls`, `url`, `uuid` | `MIT OR Apache-2.0` |

The container tests invoke system-installed FFmpeg, ffprobe and OpenSSL. They are excluded from the plugin runtime image.

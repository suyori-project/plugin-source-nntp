# Suyori NNTP source

This pre-alpha [Suyori](https://github.com/suyori-project) plugin streams a video from an NZB through a signed HTTP URL. It fetches articles over [NNTP](https://www.rfc-editor.org/rfc/rfc3977.html) with TLS, checks [yEnc](https://yence.sourceforge.net/docs/protocol/version1_3_draft.html) part sizes and CRCs, and serves the original bytes without transcoding or writing a download to disk.

[Playback integration tracking](https://github.com/suyori-project/plugin-source-nntp/issues/3) covers the complete path from Core and an indexer through the plugin runner.

## Run the source

The standalone binary listens on `0.0.0.0:8081` by default. Supply a reader endpoint, mounted credential files if the server requires authentication, and the media URL clients can reach.

```sh
export SUYORI_NNTP_HOST=news.example.org
export SUYORI_NNTP_USER_FILE=file:///run/secrets/news-user
export SUYORI_NNTP_PASSWORD_FILE=file:///run/secrets/news-password
export SUYORI_NNTP_STREAM_BASE_URL=https://media.example.org/streams
cargo run --locked --release
```

Keep the ConnectRPC endpoint on a trusted service network. Route the `/streams/` path through HTTPS and redact query strings from access logs. Each mount signs URLs with its own ephemeral key. Send range requests and release calls to the instance that issued the session. Restarting that instance invalidates its URLs.

When embedding the plugin, use `try_build_axum_router` and include the mount prefix in the stream base URL, for example `https://media.example.org/plugins/source_nntp/streams`. The RPC-only builders support probes and cannot issue stream URLs.

| Setting | Default | Purpose |
| --- | --- | --- |
| `SUYORI_NNTP_PORT` | `563` | Implicit TLS port |
| `SUYORI_NNTP_CA_FILE` | Public roots | Optional `file:///` PEM bundle replacing the trust roots |
| `SUYORI_NNTP_TLS` | `true` | Plaintext requires an anonymous tunnel on a literal loopback IP |
| `SUYORI_NNTP_TIMEOUT_SECS` | `15` | Connection and command timeout, up to 120 seconds |
| `SUYORI_NNTP_SESSION_TTL_SECS` | `3600` | Maximum session lifetime, up to 86400 seconds |
| `SUYORI_NNTP_STREAM_BASE_URL` | `http://127.0.0.1:8081/streams` | Client-facing prefix ending in `/streams` |
| `SUYORI_LISTEN_ADDR` | `0.0.0.0:8081` | Standalone listener |

## Playback and limits

`CheckAvailability` uses `STAT` when the candidate includes article IDs or NZB metadata. An authenticated reader alone cannot confirm a release. Candidates awaiting an indexer payload remain uncached, so a cached-only ranking profile can exclude them.

Core must pass the selected NZB XML in `ResolveStream.raw_payload`. The plugin checks the episode, probes sampled articles and reads the first part before returning the decoded length. Each GET validates the requested parts on demand. A later missing or corrupt article fails that transfer. HEAD, full GET and single byte ranges are supported. `ReleaseSourceSession` and expiry revoke the URL and cancel active reads.

- Supported inputs include direct video files and unencrypted stored RAR4 and [RAR5](https://www.rarlab.com/technote.htm) members. A split archive must contain one contiguous set of up to 64 volumes. Compression, encryption, parity repair and prewarming are unsupported.
- Use matching NZB and yEnc filenames, consecutive segment numbers and CRCs for each part. The parser limits NZBs to 16 MiB and 100,000 segments. Each decoded article can contain up to 2 MiB.
- Each mount allows six simultaneous NNTP readers, 16 live sessions and 64 MiB of retained article indexes. `/healthz` reports the upstream probe, live session count and retained index bytes.

## Verify

```sh
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace --locked
cargo-deny check
python3 -B tests/container/verify.py
```

The Linux container test needs Docker or `--engine podman`, Python 3.10+, OpenSSL, FFmpeg with libx264 and libass, ffprobe and an installed font. It generates its own media, reader credentials and test certificate authority. It checks TLS, signed ranges, actual decoding, seeks, subtitle rendering, upstream failure and session cleanup against the production image.

Licensed under [AGPL-3.0-or-later](LICENSE).

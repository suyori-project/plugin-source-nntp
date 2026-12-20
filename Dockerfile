FROM rust:1-slim-bookworm AS builder
RUN apt-get update && apt-get install -y --no-install-recommends cmake && rm -rf /var/lib/apt/lists/*
WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY src ./src
ARG CARGO_BUILD_JOBS=4
RUN cargo build --release --locked --bin suyori-plugin-source-nntp

FROM gcr.io/distroless/cc-debian12:nonroot
COPY --from=builder /src/target/release/suyori-plugin-source-nntp /usr/local/bin/suyori-plugin-source-nntp
USER 65532:65532
EXPOSE 8081
ENTRYPOINT ["/usr/local/bin/suyori-plugin-source-nntp"]

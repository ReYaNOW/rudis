# Multi-stage release build for rudis-server.
# MSRV >= 1.92 (workspace uses Rust edition = "2024").
FROM rust:1.92-bookworm AS builder

WORKDIR /src

# Build context is the repository root (see docker-compose.yml).
COPY Cargo.toml Cargo.lock ./
COPY crates ./crates
COPY vendor ./vendor

RUN cargo build --release --locked -p rudis-server

FROM debian:bookworm-slim AS runtime

RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates \
    && rm -rf /var/lib/apt/lists/* \
    && useradd --system --uid 10001 --home-dir /var/lib/rudis --create-home --shell /usr/sbin/nologin rudis \
    && mkdir -p /var/lib/rudis/attachments \
    && chown -R rudis:rudis /var/lib/rudis

COPY --from=builder /src/target/release/rudis-server /usr/local/bin/rudis-server

USER rudis
WORKDIR /var/lib/rudis

EXPOSE 3000 3001

ENTRYPOINT ["/usr/local/bin/rudis-server"]
CMD ["serve"]

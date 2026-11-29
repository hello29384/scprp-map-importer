# syntax=docker/dockerfile:1

# ── build stage ───────────────────────────────────────────────────────────────
# The TLS stack is rustls (no OpenSSL headers needed). Only workspace sources
# are copied in; nothing secret or environment-specific is baked into the image.
FROM rust:1-bookworm AS build
WORKDIR /build
COPY Cargo.toml Cargo.lock ./
COPY crates ./crates
RUN cargo build --release --locked -p bot

# ── runtime stage ─────────────────────────────────────────────────────────────
FROM debian:bookworm-slim
# curl is installed solely so compose.yml's /healthz check works inside the
# container; ca-certificates keeps outbound HTTPS (Roblox Open Cloud) trusted.
RUN apt-get update \
 && apt-get install -y --no-install-recommends ca-certificates curl \
 && rm -rf /var/lib/apt/lists/* \
 && groupadd --system bot \
 && useradd --system --gid bot --home-dir /nonexistent --no-create-home bot \
 && mkdir -p /app /data \
 && chown -R bot:bot /app /data

COPY --from=build /build/target/release/bot /usr/local/bin/bot

WORKDIR /app
USER bot
EXPOSE 8080

# All configuration is read from the process environment at runtime (see
# compose.yml `env_file: .env` and deploy/DOCKER.md). No secrets in the image.
ENTRYPOINT ["/usr/local/bin/bot", "node"]

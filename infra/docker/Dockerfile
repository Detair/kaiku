# syntax=docker/dockerfile:1

# ============================================================================
# Build Stage - Rust compilation
# ============================================================================
FROM rust:1.95-bookworm AS builder

WORKDIR /build

# Install build dependencies
RUN apt-get update && apt-get install -y --no-install-recommends \
    pkg-config \
    libssl-dev \
    && rm -rf /var/lib/apt/lists/*

# Copy workspace manifests first for layer caching
COPY Cargo.toml Cargo.lock ./
COPY shared/vc-common/Cargo.toml shared/vc-common/Cargo.toml
COPY shared/vc-crypto/Cargo.toml shared/vc-crypto/Cargo.toml
COPY server/Cargo.toml server/Cargo.toml
COPY client/src-tauri/Cargo.toml client/src-tauri/Cargo.toml
COPY client/src-tauri/vp8-decoder/Cargo.toml client/src-tauri/vp8-decoder/Cargo.toml
# Vendored crates behind the workspace [patch.crates-io]: Cargo needs their
# manifests for every workspace build (vc-server too). Small, so copied whole.
COPY third_party/ third_party/

# Create dummy source files for dependency caching
RUN mkdir -p \
        shared/vc-common/src shared/vc-crypto/src \
        server/src server/src/bin \
        client/src-tauri/src \
        client/src-tauri/vp8-decoder/src && \
    echo "fn main() {}" > shared/vc-common/src/lib.rs && \
    echo "fn main() {}" > shared/vc-crypto/src/lib.rs && \
    echo "fn main() {}" > server/src/lib.rs && \
    echo "fn main() {}" > server/src/main.rs && \
    echo "fn main() {}" > server/src/bin/kaiku_admin.rs && \
    echo "fn main() {}" > client/src-tauri/src/lib.rs && \
    echo "fn main() {}" > client/src-tauri/src/main.rs && \
    echo "fn main() {}" > client/src-tauri/vp8-decoder/src/lib.rs

# Build dependencies only (this layer will be cached)
RUN cargo build --release --package vc-server 2>/dev/null || true

# Copy actual source code (touch to invalidate cargo cache from dummy build)
COPY shared/ shared/
COPY server/ server/
RUN find shared/ server/ -name "*.rs" -exec touch {} +

# Copy SQLx offline query cache (required for building without a database)
COPY .sqlx/ .sqlx/

# Build the actual binary
ENV SQLX_OFFLINE=true
RUN cargo build --release --package vc-server

# ============================================================================
# Runtime Stage - Hardened minimal image (Bitnami minideb)
# ============================================================================
FROM bitnami/minideb:bookworm AS runtime

LABEL org.opencontainers.image.title="Kaiku Server"
LABEL org.opencontainers.image.description="Self-hosted voice and text chat platform"
LABEL org.opencontainers.image.vendor="Kaiku"
LABEL org.opencontainers.image.licenses="MIT OR Apache-2.0"

# Install minimal runtime dependencies
RUN install_packages ca-certificates libssl3 curl

# Create non-root user (Bitnami convention: UID 1001)
RUN useradd -r -u 1001 -g root -s /sbin/nologin voicechat

WORKDIR /app

# Copy binary from builder
COPY --from=builder /build/target/release/vc-server /app/vc-server
# Host CLI for key phones and sessions: `docker compose exec server kaiku-admin …`
COPY --from=builder /build/target/release/kaiku-admin /usr/local/bin/kaiku-admin

# Copy migrations for runtime application
COPY server/migrations /app/migrations

# Set permissions (Bitnami convention: group writable)
RUN chown -R 1001:0 /app && chmod -R g=u /app

USER 1001

# Large blocks (128 KiB and more) go straight back to the system when freed.
ENV MALLOC_MMAP_THRESHOLD_=131072

# Expose HTTP port
EXPOSE 8080

# Expose the default WebRTC UDP range. The server binds inside
# VOICE_UDP_PORT_MIN/MAX; compose sets both from RTP_PORT_MIN/MAX and publishes
# that range, which must be forwarded 1:1. Sizing: see
# docs/admin-guide/configuration/environment.md.
EXPOSE 10000-10100/udp

# Health check
HEALTHCHECK --interval=30s --timeout=10s --start-period=10s --retries=3 \
    CMD curl -sf http://localhost:8080/health || exit 1

# Run server
ENTRYPOINT ["/app/vc-server"]

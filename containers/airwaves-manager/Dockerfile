# Stage 1: Generate dependency recipe
FROM rust:1-trixie AS chef
RUN cargo install cargo-chef
WORKDIR /build

# Stage 2: Plan dependencies (only re-runs if Cargo.toml/lock change)
FROM chef AS planner
COPY Cargo.toml Cargo.lock ./
COPY src/ src/
COPY data/ data/
RUN cargo chef prepare --recipe-path recipe.json

# Stage 3: Build dependencies (cached across code changes)
FROM chef AS deps
COPY --from=planner /build/recipe.json recipe.json
RUN cargo chef cook --release --recipe-path recipe.json

# Stage 4: Build the application (only recompiles our code)
FROM deps AS builder
COPY Cargo.toml Cargo.lock ./
COPY src/ src/
COPY data/ data/
RUN cargo build --release

# Stage 5: Runtime image
FROM tailscale/tailscale:v1.106.6@sha256:b6f00ab1c0a8423591e587847c58ac21f64c043fc644a161a7f85791dbd94f45 AS vpn
FROM debian:trixie-slim

RUN apt-get update && apt-get install -y --no-install-recommends \
    ca-certificates \
    curl \
    iproute2 \
    avahi-utils \
    usbutils \
    rtl-sdr \
    util-linux \
    lm-sensors \
    && rm -rf /var/lib/apt/lists/*

COPY --from=builder /build/target/release/airwaves-manager /usr/local/bin/

LABEL org.opencontainers.image.source="https://github.com/airframesio/airwaves-os"
LABEL org.opencontainers.image.description="Airwaves OS Manager - System management API"

EXPOSE 8080

HEALTHCHECK --interval=30s --timeout=5s --retries=3 \
    CMD curl -f http://localhost:8080/health || exit 1

COPY --from=vpn /usr/local/bin/tailscale /usr/local/bin/tailscaled /usr/local/bin/
COPY fleet-entrypoint.sh fleet-enroll /usr/local/bin/
ENTRYPOINT ["/bin/sh", "/usr/local/bin/fleet-entrypoint.sh"]

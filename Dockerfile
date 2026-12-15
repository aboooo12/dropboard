# syntax=docker/dockerfile:1
# ---------- build stage ----------
# Pin the toolchain version for reproducible builds; bump it here to upgrade
FROM rust:1.88-alpine AS builder
WORKDIR /build
# rusqlite bundled needs a C compiler to build the SQLite sources
RUN apk add --no-cache musl-dev gcc

COPY Cargo.toml Cargo.lock ./
COPY src ./src

# BuildKit cache: reuse dependency downloads and build output across builds,
# so a one-line source change does not rebuild every dependency.
# The target directory lives in a cache mount, so the binary is copied out afterwards.
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/build/target \
    cargo build --release --locked \
 && cp target/release/dropboard /dropboard

# ---------- runtime stage ----------
# scratch: no shell, no package manager, just a static musl binary.
# The app makes no outbound requests (no CA certificates needed) and uses
# Unix timestamps for all times (no tzdata needed).
FROM scratch
ENV DATA_DIR=/data \
    PORT=8080
COPY --from=builder /dropboard /dropboard
VOLUME ["/data"]
EXPOSE 8080
USER 65534:65534
ENTRYPOINT ["/dropboard"]

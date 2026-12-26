# syntax=docker/dockerfile:1.7
# Multi-stage production Docker image for wx-db (Linux primary archive + Web UI)
FROM node:22-slim AS web-builder

WORKDIR /web
COPY web/package.json web/package-lock.json ./
RUN --mount=type=cache,id=wx-db-npm,target=/root/.npm \
    npm ci --no-audit --no-fund
COPY web ./
RUN npm run build

FROM rust:1-slim-bookworm AS builder

WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY crates ./crates
COPY src ./src

# Pre-build wx-server's workspace library dependencies before copying web/dist so
# frontend-only edits reuse compiled crates and only rerun build.rs and final link.
RUN --mount=type=cache,id=wx-db-cargo-registry,target=/usr/local/cargo/registry \
    --mount=type=cache,id=wx-db-cargo-git,target=/usr/local/cargo/git \
    --mount=type=cache,id=wx-db-cargo-target,target=/src/target,sharing=locked \
    cargo build --release --locked -p wx-protocol -p wx-ledger -p wx-store

COPY --from=web-builder /web/dist ./web/dist

RUN --mount=type=cache,id=wx-db-cargo-registry,target=/usr/local/cargo/registry \
    --mount=type=cache,id=wx-db-cargo-git,target=/usr/local/cargo/git \
    --mount=type=cache,id=wx-db-cargo-target,target=/src/target,sharing=locked \
    cargo build --release --locked -p wx-server --bin wx-db-server \
    && mkdir -p /out \
    && cp /src/target/release/wx-db-server /out/wx-db-server

FROM debian:bookworm-slim AS silk-builder

RUN apt-get update && apt-get install -y --no-install-recommends \
    ca-certificates \
    gcc \
    git \
    libc6-dev \
    make \
    && rm -rf /var/lib/apt/lists/*

RUN git clone --depth 1 https://github.com/kn007/silk-v3-decoder.git /tmp/silk-v3-decoder \
    && make -C /tmp/silk-v3-decoder/silk lib \
    && gcc -O3 \
       -I/tmp/silk-v3-decoder/silk/interface \
       -I/tmp/silk-v3-decoder/silk/src \
       -I/tmp/silk-v3-decoder/silk/test \
       /tmp/silk-v3-decoder/silk/test/Decoder.c \
       -L/tmp/silk-v3-decoder/silk -lSKP_SILK_SDK -lm \
       -o /usr/local/bin/silk-v3-decoder

FROM debian:bookworm-slim

RUN apt-get update && apt-get install -y --no-install-recommends \
    ca-certificates \
    curl \
    ffmpeg \
    restic \
    sqlite3 \
    && rm -rf /var/lib/apt/lists/*

COPY --from=builder /out/wx-db-server /usr/local/bin/wx-db
COPY --from=silk-builder /usr/local/bin/silk-v3-decoder /usr/local/bin/silk-v3-decoder
COPY ops/backup-restic.sh /usr/local/bin/wx-db-backup-restic.sh
RUN chmod +x /usr/local/bin/wx-db /usr/local/bin/wx-db-backup-restic.sh \
    && useradd --system --create-home --uid 1000 --shell /usr/sbin/nologin wxdb \
    && mkdir -p /data/wx-db \
    && chown wxdb:wxdb /data/wx-db

# Keep glibc per-thread malloc arenas bounded on high-vCPU Linux hosts so long-running
# background indexing and HTTP workers do not accumulate unused 64 MiB arenas.
ENV MALLOC_ARENA_MAX=2

USER wxdb
VOLUME ["/data/wx-db"]
EXPOSE 8787
HEALTHCHECK --interval=30s --timeout=5s --start-period=15s --retries=3 \
    CMD curl -fsS http://127.0.0.1:8787/api/auth/status >/dev/null || exit 1

ENTRYPOINT ["wx-db", "--root", "/data/wx-db"]
CMD ["web", "--bind", "0.0.0.0:8787"]

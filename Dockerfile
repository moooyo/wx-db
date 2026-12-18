# Multi-stage production Docker image for wx-db (Linux primary archive + Web UI)
FROM node:22-slim AS web-builder

WORKDIR /web
COPY web/package.json web/package-lock.json ./
RUN npm ci --no-audit --no-fund
COPY web ./
RUN npm run build

FROM rust:1-slim-bookworm AS builder

WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY crates ./crates
COPY src ./src
COPY docs ./docs
COPY --from=web-builder /web/dist ./web/dist

RUN cargo build --release --locked -p wx-server --bin wx-db-server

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

COPY --from=builder /src/target/release/wx-db-server /usr/local/bin/wx-db
COPY --from=silk-builder /usr/local/bin/silk-v3-decoder /usr/local/bin/silk-v3-decoder
COPY ops/backup-restic.sh /usr/local/bin/wx-db-backup-restic.sh
RUN chmod +x /usr/local/bin/wx-db /usr/local/bin/wx-db-backup-restic.sh \
    && useradd --system --create-home --uid 1000 --shell /usr/sbin/nologin wxdb \
    && mkdir -p /data/wx-db \
    && chown wxdb:wxdb /data/wx-db

USER wxdb
VOLUME ["/data/wx-db"]
EXPOSE 8787
HEALTHCHECK --interval=30s --timeout=5s --start-period=15s --retries=3 \
    CMD curl -fsS http://127.0.0.1:8787/api/auth/status >/dev/null || exit 1

ENTRYPOINT ["wx-db", "--root", "/data/wx-db"]
CMD ["web", "--bind", "0.0.0.0:8787"]

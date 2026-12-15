# Multi-stage production Docker image for wx-db (Linux primary archive + Web UI)
FROM rust:1-slim-bookworm AS builder

WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY crates ./crates
COPY src ./src
COPY docs ./docs

RUN cargo build --release --locked --bin wx-db

FROM debian:bookworm-slim AS silk-builder

RUN apt-get update && apt-get install -y --no-install-recommends \
    ca-certificates \
    gcc \
    git \
    libc6-dev \
    make \
    && rm -rf /var/lib/apt/lists/*

RUN git clone --depth 1 https://github.com/kn007/silk-v3-decoder.git /tmp/silk-v3-decoder \
    && make -C /tmp/silk-v3-decoder/silk \
    && install -m 755 /tmp/silk-v3-decoder/silk/decoder /usr/local/bin/silk-v3-decoder

FROM debian:bookworm-slim

RUN apt-get update && apt-get install -y --no-install-recommends \
    ca-certificates \
    curl \
    ffmpeg \
    restic \
    rsync \
    sqlite3 \
    && rm -rf /var/lib/apt/lists/*

COPY --from=builder /src/target/release/wx-db /usr/local/bin/wx-db
COPY --from=silk-builder /usr/local/bin/silk-v3-decoder /usr/local/bin/silk-v3-decoder
COPY ops/backup-restic.sh /usr/local/bin/wx-db-backup-restic.sh
RUN chmod +x /usr/local/bin/wx-db /usr/local/bin/wx-db-backup-restic.sh

VOLUME ["/data/wx-db"]
EXPOSE 8787

ENTRYPOINT ["wx-db", "--root", "/data/wx-db"]
CMD ["web", "--bind", "0.0.0.0:8787"]

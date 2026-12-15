#!/usr/bin/env bash
# Daily incremental encrypted Restic backup for wx-db.
# Configure RESTIC_REPOSITORY, RESTIC_PASSWORD_FILE, and optional ALERT_WEBHOOK in the environment.
set -euo pipefail
umask 077

ROOT="${WX_DB_ROOT:-/data/wx-db}"
BIN="${WX_DB_BIN:-wx-db}"
SNAP_BASE="${WX_DB_SNAP_BASE:-/tmp}"
SNAP_DIR="$(mktemp -d "${SNAP_BASE%/}/wx-db-snapshot.XXXXXX")"
SNAP="$SNAP_DIR/archive.db"
EXCL="$SNAP_DIR/corrupt.exclude"

alert() {
  if [ -n "${ALERT_WEBHOOK:-}" ]; then
    curl -fsS --max-time 15 -d "$1" "$ALERT_WEBHOOK" >/dev/null || true
  fi
}

cleanup() {
  rm -rf "$SNAP_DIR"
}

trap cleanup EXIT
trap 'alert "wx-db backup FAILED on $(hostname)"' ERR

# 1. Briefly acquire write.lock to export a portable SQLite snapshot and any known corrupt paths.
"$BIN" --root "$ROOT" snapshot "$SNAP" --corrupt-exclude "$EXCL" >/dev/null

# 2. Run Restic backup; known corrupt objects are excluded & tagged so fresh data is never blocked.
ARGS=(--tag wx-db)
if [ -s "$EXCL" ]; then
  ARGS+=(--tag degraded --exclude-file="$EXCL")
  alert "wx-db backup DEGRADED on $(hostname): corrupt blobs excluded; run wx-db repair"
fi

restic backup "${ARGS[@]}" "$SNAP" "$ROOT/objects"

#!/usr/bin/env bash
# Daily incremental encrypted Restic backup for wx-db.
# Streams `archive.db` directly into Restic via `--stdin` (zero temporary DB disk write) and
# backs up `$ROOT/objects` under a stable path so Restic always matches the parent snapshot.
# Configure RESTIC_REPOSITORY, RESTIC_PASSWORD_FILE, and optional ALERT_WEBHOOK in the environment.
set -euo pipefail
umask 077

ROOT="${WX_DB_ROOT:-/data/wx-db}"
BIN="${WX_DB_BIN:-wx-db}"
DAEMON_URL="${WX_DB_URL:-http://127.0.0.1:8787}"
API_TOKEN="${WX_DB_API_TOKEN:-}"
STATE_DIR="${WX_DB_BACKUP_STATE_DIR:-/tmp/wx-db-backup}"
mkdir -p "$STATE_DIR"
LOCK_FILE="$STATE_DIR/backup.lock"
EXCL="$STATE_DIR/corrupt.exclude"
HDRS="$STATE_DIR/snapshot.headers"

alert() {
  if [ -n "${ALERT_WEBHOOK:-}" ]; then
    curl -fsS --max-time 15 -d "$1" "$ALERT_WEBHOOK" >/dev/null || true
  fi
}

cleanup() {
  rm -f "$EXCL" "$HDRS"
}

trap cleanup EXIT
trap 'alert "wx-db backup FAILED on $(hostname)"' ERR

# Prevent overlapping backup runs on the fixed state directory.
exec 9>"$LOCK_FILE"
if command -v flock >/dev/null 2>&1; then
  flock -n 9 || { echo "wx-db backup already running" >&2; exit 0; }
fi

: > "$EXCL"
: > "$HDRS"

# 1. Stream a consistent SQLite snapshot directly into Restic (--stdin) with zero temp DB disk
#    writes. Prefer the live daemon's `/api/admin/maintenance/snapshot` endpoint so backups never
#    contend with `WriteActor`'s persistent `write.lock`; fall back to offline CLI snapshot only
#    when the daemon is unreachable.
SNAP_URL="${DAEMON_URL%/}/api/admin/maintenance/snapshot"
CURL_AUTH=()
if [ -n "$API_TOKEN" ]; then
  CURL_AUTH=(-H "Authorization: Bearer ${API_TOKEN}")
fi

if curl -fsS --max-time 5 "${CURL_AUTH[@]}" "${DAEMON_URL%/}/api/admin/maintenance/status" >/dev/null 2>&1; then
  curl -fsS "${CURL_AUTH[@]}" -D "$HDRS" "$SNAP_URL" \
    | restic backup --tag wx-db --tag db --stdin --stdin-filename archive.db
  # Populate `$EXCL` from `X-Wx-Db-Corrupt-Blobs` header (comma-separated SHA-256 hex list).
  CORRUPT_CSV="$(awk -F': *' 'tolower($1) == "x-wx-db-corrupt-blobs" { gsub(/\r/, "", $2); print $2 }' "$HDRS")"
  if [ -n "$CORRUPT_CSV" ]; then
    IFS=',' read -r -a CORRUPT_ARR <<< "$CORRUPT_CSV"
    for sha in "${CORRUPT_ARR[@]}"; do
      [ -n "$sha" ] && printf 'objects/%s/%s\n' "${sha:0:2}" "$sha" >> "$EXCL"
    done
  fi
else
  "$BIN" --root "$ROOT" snapshot - --corrupt-exclude "$EXCL" \
    | restic backup --tag wx-db --tag db --stdin --stdin-filename archive.db
fi

# 2. Back up immutable `$ROOT/objects` using its stable path so Restic matches the parent snapshot
#    and skips unchanged files via stat() instead of re-hashing the entire object store daily.
OBJ_ARGS=(--tag wx-db --tag objects)
if [ -s "$EXCL" ]; then
  OBJ_ARGS+=(--tag degraded --exclude-file="$EXCL")
  alert "wx-db backup DEGRADED on $(hostname): corrupt blobs excluded; run wx-db repair"
fi

restic backup "${OBJ_ARGS[@]}" "$ROOT/objects"

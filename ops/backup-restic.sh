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
LOCK_FILE="${WX_DB_BACKUP_LOCK_FILE:-${WX_DB_BACKUP_STATE_DIR:+$WX_DB_BACKUP_STATE_DIR/backup.lock}}"
LOCK_FILE="${LOCK_FILE:-$ROOT/backup.lock}"
mkdir -p "$(dirname "$LOCK_FILE")"
RUN_DIR="$(mktemp -d "${TMPDIR:-/tmp}/wx-db-backup.XXXXXX")"
chmod 0700 "$RUN_DIR"
EXCL="$RUN_DIR/corrupt.exclude"
HDRS="$RUN_DIR/snapshot.headers"
CURL_CFG="$RUN_DIR/curl.cfg"
SNAP_FIFO="$RUN_DIR/snapshot.fifo"
ACTIVE_RESTIC_PID=""

alert() {
  if [ -n "${ALERT_WEBHOOK:-}" ]; then
    curl -fsS --max-time 15 -d "$1" "$ALERT_WEBHOOK" >/dev/null || true
  fi
}

cleanup() {
  if [ -n "$ACTIVE_RESTIC_PID" ] && kill -0 "$ACTIVE_RESTIC_PID" 2>/dev/null; then
    kill -TERM "$ACTIVE_RESTIC_PID" 2>/dev/null || true
  fi
  rm -rf "$RUN_DIR"
}

trap cleanup EXIT
trap 'alert "wx-db backup FAILED on $(hostname)"' ERR

# Prevent overlapping backup runs on this archive root.
exec 9>"$LOCK_FILE"
if command -v flock >/dev/null 2>&1; then
  flock -n 9 || { echo "wx-db backup already running" >&2; exit 0; }
fi

: > "$EXCL"
: > "$HDRS"

# Stream a DB snapshot producer into Restic without ever committing a 0-byte or truncated
# snapshot if the producer exits non-zero.
stream_to_restic() {
  if restic backup --help 2>&1 | grep -q -- '--stdin-from-command'; then
    restic backup --tag wx-db --tag db --stdin-filename archive.db --stdin-from-command -- "$@"
    return $?
  fi

  # Fallback for Restic < 0.17 (e.g. Debian bookworm): keep the FIFO write end open in this
  # shell while the producer runs so Restic cannot observe clean EOF and commit a partial
  # snapshot when the producer fails.
  rm -f "$SNAP_FIFO"
  mkfifo "$SNAP_FIFO"
  restic backup --tag wx-db --tag db --stdin --stdin-filename archive.db < "$SNAP_FIFO" &
  local restic_pid=$!
  ACTIVE_RESTIC_PID="$restic_pid"
  exec 4>"$SNAP_FIFO"

  local prod_rc=0
  "$@" >&4 || prod_rc=$?
  if [ "$prod_rc" -ne 0 ]; then
    kill -TERM "$restic_pid" 2>/dev/null || true
    local waited=0
    while kill -0 "$restic_pid" 2>/dev/null && [ "$waited" -lt 20 ]; do
      sleep 0.25
      waited=$((waited + 1))
    done
    if kill -0 "$restic_pid" 2>/dev/null; then
      kill -KILL "$restic_pid" 2>/dev/null || true
    fi
    exec 4>&-
    wait "$restic_pid" 2>/dev/null || true
    ACTIVE_RESTIC_PID=""
    rm -f "$SNAP_FIFO"
    return "$prod_rc"
  fi

  exec 4>&-
  local restic_rc=0
  wait "$restic_pid" || restic_rc=$?
  ACTIVE_RESTIC_PID=""
  rm -f "$SNAP_FIFO"
  return "$restic_rc"
}

# 1. Stream a consistent SQLite snapshot directly into Restic with zero temp DB disk writes.
#    Prefer the live daemon's `/api/admin/maintenance/snapshot` endpoint so backups never
#    contend with `WriteActor`'s persistent `write.lock`; fall back to offline CLI snapshot
#    when the daemon is unavailable.
STATUS_URL="${DAEMON_URL%/}/api/admin/maintenance/status"
SNAP_URL="${DAEMON_URL%/}/api/admin/maintenance/snapshot"
CURL_AUTH=()
if [ -n "$API_TOKEN" ]; then
  # Pass Authorization via a mode-0600 config file so the token is never exposed in `ps` argv.
  ESCAPED_TOKEN="${API_TOKEN//\\/\\\\}"
  ESCAPED_TOKEN="${ESCAPED_TOKEN//\"/\\\"}"
  printf 'header = "Authorization: Bearer %s"\n' "$ESCAPED_TOKEN" > "$CURL_CFG"
  CURL_AUTH=(-K "$CURL_CFG")
fi

STATUS_CODE="000"
STATUS_RC=0
STATUS_CODE="$(curl -s -o /dev/null -w '%{http_code}' --connect-timeout 5 --max-time 10 "${CURL_AUTH[@]}" "$STATUS_URL")" || STATUS_RC=$?

if [ "$STATUS_RC" -eq 0 ] && [ "$STATUS_CODE" = "200" ]; then
  stream_to_restic curl -fsS --connect-timeout 10 --speed-time 60 --speed-limit 1024 \
    "${CURL_AUTH[@]}" -D "$HDRS" "$SNAP_URL"
  # Populate `$EXCL` from `X-Wx-Db-Corrupt-Blobs` header (comma-separated SHA-256 hex list).
  CORRUPT_CSV="$(awk -F': *' 'tolower($1) == "x-wx-db-corrupt-blobs" { gsub(/\r/, "", $2); print $2 }' "$HDRS")"
  if [ -n "$CORRUPT_CSV" ]; then
    IFS=',' read -r -a CORRUPT_ARR <<< "$CORRUPT_CSV"
    for sha in "${CORRUPT_ARR[@]}"; do
      [ -n "$sha" ] && printf 'objects/%s/%s\n' "${sha:0:2}" "$sha" >> "$EXCL"
    done
  fi
else
  if [ "$STATUS_RC" -eq 0 ]; then
    echo "wx-db backup: WARNING: daemon status check at ${STATUS_URL} returned HTTP ${STATUS_CODE} (check WX_DB_API_TOKEN or daemon health); falling back to local CLI snapshot" >&2
  else
    echo "wx-db backup: daemon at ${STATUS_URL} unreachable (curl exit ${STATUS_RC}, HTTP ${STATUS_CODE}); using local CLI snapshot" >&2
  fi
  stream_to_restic "$BIN" --root "$ROOT" snapshot - --corrupt-exclude "$EXCL"
fi

# 2. Back up immutable `$ROOT/objects` using its stable path so Restic matches the parent snapshot
#    and skips unchanged files via stat() instead of re-hashing the entire object store daily.
OBJ_ARGS=(--tag wx-db --tag objects)
if [ -s "$EXCL" ]; then
  OBJ_ARGS+=(--tag degraded --exclude-file="$EXCL")
  alert "wx-db backup DEGRADED on $(hostname): corrupt blobs excluded; run wx-db repair"
fi

restic backup "${OBJ_ARGS[@]}" "$ROOT/objects"

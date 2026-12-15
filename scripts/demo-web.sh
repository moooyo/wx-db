#!/usr/bin/env bash
# Launch a self-contained demo instance of wx-db Web UI for rapid styling & motion iteration.
#
# Usage:
#   ./scripts/demo-web.sh            # Build Vite + wx-db, seed demo archive, serve on :8787
#   ./scripts/demo-web.sh --dev      # Run wx-db API on :8787 + Vite HMR dev server on :5173
#   ./scripts/demo-web.sh --reuse    # Keep existing /tmp/wx-db-demo-archive without reseeding
#   ./scripts/demo-web.sh --no-build # Skip npm/cargo build steps
set -euo pipefail

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
export PATH="$HOME/.cargo/bin:$PATH"

DEMO_ROOT="${WX_DB_DEMO_ROOT:-/tmp/wx-db-demo-archive}"
BIND="${WX_DB_DEMO_BIND:-127.0.0.1:8787}"
DEV_MODE=0
REUSE=0
NO_BUILD=0

for arg in "$@"; do
  case "$arg" in
    --dev) DEV_MODE=1 ;;
    --reuse) REUSE=1 ;;
    --no-build) NO_BUILD=1 ;;
    -h|--help)
      sed -n '2,8p' "$0"
      exit 0
      ;;
    *)
      echo "Unknown option: $arg" >&2
      exit 1
      ;;
  esac
done

BIN="$REPO_ROOT/target/debug/wx-db"

if [[ "$NO_BUILD" -eq 0 ]]; then
  if [[ "$DEV_MODE" -eq 0 ]]; then
    echo "==> Building Vite frontend..."
    npm --prefix "$REPO_ROOT/web" run build
  fi
  echo "==> Building wx-db binary..."
  (cd "$REPO_ROOT" && cargo build --bin wx-db)
fi

if [[ "$REUSE" -eq 0 || ! -f "$DEMO_ROOT/archive.db" ]]; then
  echo "==> Seeding demo archive at $DEMO_ROOT..."
  python3 "$REPO_ROOT/scripts/seed_demo.py" --root "$DEMO_ROOT" --bin "$BIN"
fi

if [[ "$DEV_MODE" -eq 1 ]]; then
  echo "==> Starting wx-db API ($BIND) + Vite HMR (http://127.0.0.1:5173)..."
  "$BIN" --root "$DEMO_ROOT" web --bind "$BIND" --no-auth &
  API_PID=$!
  trap 'kill "$API_PID" 2>/dev/null || true' EXIT INT TERM
  npm --prefix "$REPO_ROOT/web" run dev -- --host 127.0.0.1 --port 5173
else
  echo "==> Starting wx-db Web UI at http://$BIND/chat/hike%40chatroom"
  exec "$BIN" --root "$DEMO_ROOT" web --bind "$BIND" --no-auth
fi

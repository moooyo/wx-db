#!/usr/bin/env bash
# Build wx-db production Docker images on a dedicated Linux builder host, stream them
# directly to the production runtime host via `docker save | docker load`, and restart
# services with `--no-build` so production hosts never compile Rust or hold build caches.
#
# Usage:
#   BUILD_HOST=<builder-ssh-alias> DEPLOY_HOST=<prod-ssh-alias> DEPLOY_DIR=/path/to/compose \
#     ops/deploy-remote.sh [--ref HEAD] [--image wx-db:latest] [--with-enrich] [--dry-run]
set -euo pipefail

BUILD_HOST="${BUILD_HOST:-}"
DEPLOY_HOST="${DEPLOY_HOST:-}"
DEPLOY_DIR="${DEPLOY_DIR:-}"
IMAGE_TAG="${IMAGE_TAG:-wx-db:latest}"
ENRICH_IMAGE_TAG="${ENRICH_IMAGE_TAG:-wx-db-enrich:latest}"
ENRICH_DOCKERFILE="${ENRICH_DOCKERFILE:-Dockerfile}"
SERVICE="${SERVICE:-wx-db}"
ENRICH_SERVICE="${ENRICH_SERVICE:-wx-db-enrich}"
GIT_REF="${GIT_REF:-HEAD}"
WITH_ENRICH=0
PRUNE_BUILDER=0
DRY_RUN=0

usage() {
  cat <<'EOF'
Usage:
  BUILD_HOST=<builder> DEPLOY_HOST=<runtime> DEPLOY_DIR=<dir> ops/deploy-remote.sh [options]

Options:
  --build-host <host>          SSH host alias where `docker build` runs (env: BUILD_HOST)
  --deploy-host <host>         SSH host alias where containers run (env: DEPLOY_HOST)
  --deploy-dir <dir>           Directory containing docker-compose.yml on DEPLOY_HOST (env: DEPLOY_DIR)
  --ref <git-ref>              Git ref to archive and build (default: HEAD)
  --image <tag>                Primary wx-db image tag (default: wx-db:latest)
  --enrich-image <tag>         Enrich sidecar image tag (default: wx-db-enrich:latest)
  --enrich-dockerfile <file>   Dockerfile in ops/enrich-sidecar (default: Dockerfile, e.g. Dockerfile.vulkan)
  --service <name>             Compose service name to recreate (default: wx-db)
  --enrich-service <name>      Compose enrich service name when --with-enrich is set (default: wx-db-enrich)
  --with-enrich                Also build, transfer, and recreate the enrich sidecar service
  --prune-builder              Prune dangling build cache on BUILD_HOST after transfer
  --dry-run                    Print planned commands without executing remote changes
  -h, --help                   Show this help
EOF
}

while [ $# -gt 0 ]; do
  case "$1" in
    --build-host) BUILD_HOST="$2"; shift 2 ;;
    --deploy-host) DEPLOY_HOST="$2"; shift 2 ;;
    --deploy-dir) DEPLOY_DIR="$2"; shift 2 ;;
    --ref) GIT_REF="$2"; shift 2 ;;
    --image) IMAGE_TAG="$2"; shift 2 ;;
    --enrich-image) ENRICH_IMAGE_TAG="$2"; shift 2 ;;
    --enrich-dockerfile) ENRICH_DOCKERFILE="$2"; shift 2 ;;
    --service) SERVICE="$2"; shift 2 ;;
    --enrich-service) ENRICH_SERVICE="$2"; shift 2 ;;
    --with-enrich) WITH_ENRICH=1; shift ;;
    --prune-builder) PRUNE_BUILDER=1; shift ;;
    --dry-run) DRY_RUN=1; shift ;;
    -h|--help) usage; exit 0 ;;
    *) echo "Unknown option: $1" >&2; usage >&2; exit 2 ;;
  esac
done

if [ -z "$BUILD_HOST" ] || [ -z "$DEPLOY_HOST" ] || [ -z "$DEPLOY_DIR" ]; then
  echo "Error: BUILD_HOST, DEPLOY_HOST, and DEPLOY_DIR are required." >&2
  usage >&2
  exit 2
fi

if [ "$BUILD_HOST" = "$DEPLOY_HOST" ]; then
  echo "Error: BUILD_HOST and DEPLOY_HOST must be distinct to avoid building on production." >&2
  exit 2
fi

ROOT_DIR="$(cd "$(dirname "$0")/.." && pwd)"
COMMIT_SHA="$(git -C "$ROOT_DIR" rev-parse --short "$GIT_REF")"
REMOTE_TMP="/tmp/wx-db-build-${COMMIT_SHA}-$$"
SSH_OPTS=(-o BatchMode=yes)

SERVICES=("$SERVICE")
if [ "$WITH_ENRICH" = "1" ]; then
  SERVICES+=("$ENRICH_SERVICE")
fi
SERVICE_ARGS=""
for svc in "${SERVICES[@]}"; do
  SERVICE_ARGS="${SERVICE_ARGS} '${svc}'"
done

log() {
  printf '[deploy-remote] %s\n' "$*"
}

if [ "$DRY_RUN" = "1" ]; then
  log "DRY RUN (ref=${GIT_REF} -> ${COMMIT_SHA})"
  log "1. Stream git archive ${COMMIT_SHA} to ${BUILD_HOST}:${REMOTE_TMP}"
  log "2. Build ${IMAGE_TAG} on ${BUILD_HOST} (and ${ENRICH_IMAGE_TAG} via ${ENRICH_DOCKERFILE} if --with-enrich=${WITH_ENRICH})"
  log "3. Stream docker save | gzip from ${BUILD_HOST} -> gunzip | docker load on ${DEPLOY_HOST}"
  log "4. Run 'cd ${DEPLOY_DIR} && docker compose up -d --no-build${SERVICE_ARGS}' on ${DEPLOY_HOST}"
  exit 0
fi

cleanup_builder() {
  ssh "${SSH_OPTS[@]}" "$BUILD_HOST" "rm -rf '$REMOTE_TMP'" >/dev/null 2>&1 || true
}
trap cleanup_builder EXIT

log "1/4 Streaming git archive ${COMMIT_SHA} to ${BUILD_HOST}:${REMOTE_TMP}..."
ssh "${SSH_OPTS[@]}" "$BUILD_HOST" "rm -rf '$REMOTE_TMP' && mkdir -p '$REMOTE_TMP'"
git -C "$ROOT_DIR" archive "$GIT_REF" | ssh "${SSH_OPTS[@]}" "$BUILD_HOST" "tar -xf - -C '$REMOTE_TMP'"

log "2/4 Building ${IMAGE_TAG} on ${BUILD_HOST}..."
ssh "${SSH_OPTS[@]}" "$BUILD_HOST" "cd '$REMOTE_TMP' && docker build -t '$IMAGE_TAG' ."
if [ "$WITH_ENRICH" = "1" ]; then
  log "    Building ${ENRICH_IMAGE_TAG} (${ENRICH_DOCKERFILE}) on ${BUILD_HOST}..."
  ssh "${SSH_OPTS[@]}" "$BUILD_HOST" "cd '$REMOTE_TMP/ops/enrich-sidecar' && docker build -f '$ENRICH_DOCKERFILE' -t '$ENRICH_IMAGE_TAG' ."
fi

transfer_image() {
  local tag="$1"
  log "3/4 Streaming ${tag} from ${BUILD_HOST} -> ${DEPLOY_HOST} (docker save | gzip -> docker load)..."
  ssh "${SSH_OPTS[@]}" "$BUILD_HOST" "docker save '$tag' | gzip -1" \
    | ssh "${SSH_OPTS[@]}" "$DEPLOY_HOST" "gunzip | docker load"
}

transfer_image "$IMAGE_TAG"
if [ "$WITH_ENRICH" = "1" ]; then
  transfer_image "$ENRICH_IMAGE_TAG"
fi

log "4/4 Recreating ${SERVICES[*]} on ${DEPLOY_HOST} with --no-build..."
ssh "${SSH_OPTS[@]}" "$DEPLOY_HOST" "cd '$DEPLOY_DIR' && docker compose up -d --no-build${SERVICE_ARGS}"

if [ "$PRUNE_BUILDER" = "1" ]; then
  log "Pruning dangling builder cache on ${BUILD_HOST}..."
  ssh "${SSH_OPTS[@]}" "$BUILD_HOST" "docker builder prune -f >/dev/null"
fi

log "Done: deployed ${IMAGE_TAG} (${COMMIT_SHA}) to ${DEPLOY_HOST} without local compilation."

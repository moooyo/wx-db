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

require_arg() {
  if [ "$2" -lt 2 ]; then
    echo "Error: $1 requires an argument." >&2
    usage >&2
    exit 2
  fi
}

while [ $# -gt 0 ]; do
  case "$1" in
    --build-host) require_arg "$1" "$#"; BUILD_HOST="$2"; shift 2 ;;
    --deploy-host) require_arg "$1" "$#"; DEPLOY_HOST="$2"; shift 2 ;;
    --deploy-dir) require_arg "$1" "$#"; DEPLOY_DIR="$2"; shift 2 ;;
    --ref) require_arg "$1" "$#"; GIT_REF="$2"; shift 2 ;;
    --image) require_arg "$1" "$#"; IMAGE_TAG="$2"; shift 2 ;;
    --enrich-image) require_arg "$1" "$#"; ENRICH_IMAGE_TAG="$2"; shift 2 ;;
    --enrich-dockerfile) require_arg "$1" "$#"; ENRICH_DOCKERFILE="$2"; shift 2 ;;
    --service) require_arg "$1" "$#"; SERVICE="$2"; shift 2 ;;
    --enrich-service) require_arg "$1" "$#"; ENRICH_SERVICE="$2"; shift 2 ;;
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

reject_control_chars() {
  local LC_ALL=C
  local name="$1"
  local val="$2"
  local re='[[:cntrl:]]'
  if [[ "$val" =~ $re ]]; then
    echo "Error: ${name} must not contain control characters or newlines." >&2
    exit 2
  fi
}

validate_ssh_host() {
  local LC_ALL=C
  local name="$1"
  local val="$2"
  local re='^([A-Za-z0-9_][A-Za-z0-9._-]*@)?(\[[0-9A-Fa-f:.]+\]|[A-Za-z0-9_][A-Za-z0-9._-]*)(:[0-9]{1,5})?$'
  reject_control_chars "$name" "$val"
  if [[ "$val" == -* ]]; then
    echo "Error: ${name} must not start with '-'." >&2
    exit 2
  fi
  if ! [[ "$val" =~ $re ]]; then
    echo "Error: ${name} is not a valid SSH host specification: ${val}" >&2
    exit 2
  fi
}

validate_service_name() {
  local LC_ALL=C
  local name="$1"
  local val="$2"
  local re='^[A-Za-z0-9][A-Za-z0-9._-]*$'
  reject_control_chars "$name" "$val"
  if [[ "$val" == -* ]] || ! [[ "$val" =~ $re ]]; then
    echo "Error: ${name} is not a valid Compose service name: ${val}" >&2
    exit 2
  fi
}

validate_image_tag() {
  local LC_ALL=C
  local name="$1"
  local val="$2"
  local re='^[A-Za-z0-9][A-Za-z0-9._/:@-]*$'
  reject_control_chars "$name" "$val"
  if [[ "$val" == -* ]] || ! [[ "$val" =~ $re ]]; then
    echo "Error: ${name} is not a valid Docker image tag: ${val}" >&2
    exit 2
  fi
}

validate_dockerfile_name() {
  local LC_ALL=C
  local name="$1"
  local val="$2"
  local re='^[A-Za-z0-9][A-Za-z0-9._-]*$'
  reject_control_chars "$name" "$val"
  if [[ "$val" == -* ]] || [[ "$val" == */* ]] || [[ "$val" == *..* ]] || ! [[ "$val" =~ $re ]]; then
    echo "Error: ${name} must be a plain filename without '/', '..', or leading '-': ${val}" >&2
    exit 2
  fi
}

validate_deploy_dir() {
  local LC_ALL=C
  local name="$1"
  local val="$2"
  local dotdot_re='(^|/)\.\.(/|$)'
  local re='^/[A-Za-z0-9._/@+ -]*$'
  reject_control_chars "$name" "$val"
  if [[ "$val" != /* ]]; then
    echo "Error: ${name} must be an absolute path starting with '/': ${val}" >&2
    exit 2
  fi
  if [[ "$val" =~ $dotdot_re ]]; then
    echo "Error: ${name} must not contain '..' path traversal components: ${val}" >&2
    exit 2
  fi
  if ! [[ "$val" =~ $re ]]; then
    echo "Error: ${name} contains invalid characters: ${val}" >&2
    exit 2
  fi
}

validate_git_ref() {
  local LC_ALL=C
  local name="$1"
  local val="$2"
  local re='^[A-Za-z0-9][A-Za-z0-9._/@^~-]*$'
  reject_control_chars "$name" "$val"
  if [ -z "$val" ] || [[ "$val" == -* ]] || ! [[ "$val" =~ $re ]]; then
    echo "Error: ${name} is not a valid git ref: ${val}" >&2
    exit 2
  fi
}

validate_remote_tmp() {
  local LC_ALL=C
  local val="$1"
  local re='^/tmp/wx-db-build\.[A-Za-z0-9._-]+$'
  [[ -n "$val" && "$val" =~ $re ]]
}

shell_escape() {
  printf '%q' "$1"
}

validate_ssh_host "BUILD_HOST" "$BUILD_HOST"
validate_ssh_host "DEPLOY_HOST" "$DEPLOY_HOST"
validate_deploy_dir "DEPLOY_DIR" "$DEPLOY_DIR"
validate_image_tag "IMAGE_TAG" "$IMAGE_TAG"
validate_image_tag "ENRICH_IMAGE_TAG" "$ENRICH_IMAGE_TAG"
validate_dockerfile_name "ENRICH_DOCKERFILE" "$ENRICH_DOCKERFILE"
validate_service_name "SERVICE" "$SERVICE"
validate_service_name "ENRICH_SERVICE" "$ENRICH_SERVICE"
validate_git_ref "GIT_REF" "$GIT_REF"

if [ "$BUILD_HOST" = "$DEPLOY_HOST" ]; then
  echo "Error: BUILD_HOST and DEPLOY_HOST must be distinct to avoid building on production." >&2
  exit 2
fi

ROOT_DIR="$(cd "$(dirname "$0")/.." && pwd)"
COMMIT_SHA="$(git -C "$ROOT_DIR" rev-parse --verify --short "${GIT_REF}^{commit}")"
if ! [[ "$COMMIT_SHA" =~ ^[0-9a-f]{4,40}$ ]]; then
  echo "Error: failed to resolve commit SHA for ref: ${GIT_REF}" >&2
  exit 2
fi
SSH_OPTS=(-o BatchMode=yes)

IMAGE_TAG_Q="$(shell_escape "$IMAGE_TAG")"
ENRICH_IMAGE_TAG_Q="$(shell_escape "$ENRICH_IMAGE_TAG")"
ENRICH_DOCKERFILE_Q="$(shell_escape "$ENRICH_DOCKERFILE")"
DEPLOY_DIR_Q="$(shell_escape "$DEPLOY_DIR")"

SERVICES=("$SERVICE")
if [ "$WITH_ENRICH" = "1" ]; then
  SERVICES+=("$ENRICH_SERVICE")
fi
SERVICE_ARGS=""
for svc in "${SERVICES[@]}"; do
  SERVICE_ARGS="${SERVICE_ARGS} $(shell_escape "$svc")"
done

log() {
  printf '[deploy-remote] %s\n' "$*"
}

if [ "$DRY_RUN" = "1" ]; then
  log "DRY RUN (ref=${GIT_REF} -> ${COMMIT_SHA})"
  log "1. Create private temp dir on ${BUILD_HOST} via 'mktemp -d /tmp/wx-db-build.XXXXXXXXXX' and stream git archive ${COMMIT_SHA}"
  log "2. Build ${IMAGE_TAG} on ${BUILD_HOST} (and ${ENRICH_IMAGE_TAG} via ${ENRICH_DOCKERFILE} if --with-enrich=${WITH_ENRICH})"
  log "3. Stream docker save | gzip from ${BUILD_HOST} -> gunzip | docker load on ${DEPLOY_HOST}"
  log "4. Run 'cd -- ${DEPLOY_DIR_Q} && docker compose up -d --no-build${SERVICE_ARGS}' on ${DEPLOY_HOST}"
  exit 0
fi

REMOTE_TMP=""
cleanup_builder() {
  if validate_remote_tmp "$REMOTE_TMP"; then
    local tmp_q
    tmp_q="$(shell_escape "$REMOTE_TMP")"
    ssh "${SSH_OPTS[@]}" -- "$BUILD_HOST" "rm -rf -- ${tmp_q}" >/dev/null 2>&1 || true
  fi
}
trap cleanup_builder EXIT
trap 'exit 130' INT
trap 'exit 143' TERM

REMOTE_TMP="$(ssh "${SSH_OPTS[@]}" -- "$BUILD_HOST" 'mktemp -d /tmp/wx-db-build.XXXXXXXXXX')"
if ! validate_remote_tmp "$REMOTE_TMP"; then
  echo "Error: remote mktemp returned unexpected directory: ${REMOTE_TMP}" >&2
  REMOTE_TMP=""
  exit 1
fi
REMOTE_TMP_Q="$(shell_escape "$REMOTE_TMP")"
REMOTE_ENRICH_DIR_Q="$(shell_escape "${REMOTE_TMP}/ops/enrich-sidecar")"

log "1/4 Streaming git archive ${COMMIT_SHA} to ${BUILD_HOST}:${REMOTE_TMP}..."
git -C "$ROOT_DIR" archive "$COMMIT_SHA" \
  | ssh "${SSH_OPTS[@]}" -- "$BUILD_HOST" "tar --no-same-owner --no-same-permissions -xf - -C ${REMOTE_TMP_Q}"

log "2/4 Building ${IMAGE_TAG} on ${BUILD_HOST}..."
ssh "${SSH_OPTS[@]}" -- "$BUILD_HOST" "cd -- ${REMOTE_TMP_Q} && docker build -t ${IMAGE_TAG_Q} ."
if [ "$WITH_ENRICH" = "1" ]; then
  log "    Building ${ENRICH_IMAGE_TAG} (${ENRICH_DOCKERFILE}) on ${BUILD_HOST}..."
  ssh "${SSH_OPTS[@]}" -- "$BUILD_HOST" "cd -- ${REMOTE_ENRICH_DIR_Q} && docker build -f ${ENRICH_DOCKERFILE_Q} -t ${ENRICH_IMAGE_TAG_Q} ."
fi

transfer_image() {
  local tag="$1"
  local tag_q
  tag_q="$(shell_escape "$tag")"
  log "3/4 Streaming ${tag} from ${BUILD_HOST} -> ${DEPLOY_HOST} (docker save | gzip -> docker load)..."
  ssh "${SSH_OPTS[@]}" -- "$BUILD_HOST" "docker save ${tag_q} | gzip -1" \
    | ssh "${SSH_OPTS[@]}" -- "$DEPLOY_HOST" "gunzip | docker load"
}

transfer_image "$IMAGE_TAG"
if [ "$WITH_ENRICH" = "1" ]; then
  transfer_image "$ENRICH_IMAGE_TAG"
fi

log "4/4 Recreating ${SERVICES[*]} on ${DEPLOY_HOST} with --no-build..."
ssh "${SSH_OPTS[@]}" -- "$DEPLOY_HOST" "cd -- ${DEPLOY_DIR_Q} && docker compose up -d --no-build${SERVICE_ARGS}"

if [ "$PRUNE_BUILDER" = "1" ]; then
  log "Pruning dangling builder cache on ${BUILD_HOST}..."
  ssh "${SSH_OPTS[@]}" -- "$BUILD_HOST" "docker builder prune -f >/dev/null"
fi

log "Done: deployed ${IMAGE_TAG} (${COMMIT_SHA}) to ${DEPLOY_HOST} without local compilation."

# Shared helpers for ops/e2e-gitlab. Source it; do not run it.
set -euo pipefail
unset CDPATH # with it, cd can go elsewhere, and prints where it went
E2E_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
STAND_SRC="$(cd "$E2E_DIR/../stand" && pwd)"
LANTERNFISH_DATA="${LANTERNFISH_DATA:-$HOME/lanternfish-data}"
# Compose project. Default lf-e2e-gitlab; the scm-gitlab lane sets lf-scm-gitlab.
PROJECT="${LF_E2E_GITLAB_PROJECT:-lf-e2e-gitlab}"
case "$PROJECT" in lf-*) ;; *) echo "e2e-gitlab: project must start with lf-" >&2; exit 1 ;; esac
export LF_E2E_GITLAB_RUN="${LF_E2E_GITLAB_RUN:-$LANTERNFISH_DATA/tmp/e2e-gitlab/$PROJECT}"
PORTS=(18929 18945)
IMAGE_GB=6             # allowance for the GitLab CE image (19.6.2-ce.0: 5.37 GB)
DISK_FLOOR_GB="${LF_E2E_GITLAB_DISK_FLOOR_GB:-30}"
MEM_NEED_MB="${LF_E2E_GITLAB_MEM_MB:-4608}"   # 4.5 GB of Docker VM memory not in use
DISK_PATH="${HOME:?}"

# The only way these scripts call compose: always this project.
dc() { docker compose -p "$PROJECT" -f "$E2E_DIR/compose.yaml" "$@"; }

# What ops/stand/seed-gitlab.sh needs to drive this stand.
export STAND_SECRETS="$LF_E2E_GITLAB_RUN/secrets.env"
export STAND_WORK="$LF_E2E_GITLAB_RUN/work"
export STAND_GITLAB_URL=http://127.0.0.1:18929
export STAND_COMPOSE="docker compose -p $PROJECT -f $E2E_DIR/compose.yaml"

die() { echo "e2e-gitlab: $*" >&2; exit 1; }
log() { echo "[$(date +%H:%M:%S)] e2e-gitlab: $*" >&2; }

# Free space on $DISK_PATH in whole GB (df -g rounds down).
free_gb() { df -g "$DISK_PATH" | awk 'NR==2 {print $4}'; }

# Docker VM memory not used by running containers, in MB.
docker_free_mb() {
  local total used
  total=$(docker info --format '{{.MemTotal}}') || return 1
  used=$(docker stats --no-stream --format '{{.MemUsage}}' | awk '
    { split($1, a, /[A-Za-z]+/); v = a[1]; u = $1; sub(/^[0-9.]+/, "", u)
      if (u == "KiB" || u == "kB") v /= 1024; else if (u == "GiB" || u == "GB") v *= 1024
      else if (u == "B") v /= 1048576; s += v }
    END { printf "%d", s }')
  echo $(( total / 1048576 - used ))
}

# GL§14.4 preconditions. Prints the numbers; non-zero exit when one fails.
# Read-only: it never pulls, starts, stops or removes anything.
preflight() {
  command -v docker >/dev/null || { echo "docker not found"; return 1; }
  docker info >/dev/null 2>&1 || { echo "docker is not reachable"; return 1; }
  local free mem ok=0
  free=$(free_gb); mem=$(docker_free_mb)
  echo "disk: $free GB free on $DISK_PATH; need >= $((DISK_FLOOR_GB + IMAGE_GB)) GB ($DISK_FLOOR_GB GB floor + $IMAGE_GB GB image)"
  [ "$free" -ge $((DISK_FLOOR_GB + IMAGE_GB)) ] || { echo "disk: FAIL"; ok=1; }
  echo "docker memory: $mem MB not used by running containers; need >= $MEM_NEED_MB MB"
  [ "$mem" -ge "$MEM_NEED_MB" ] || { echo "docker memory: FAIL"; ok=1; }
  return $ok
}

# A private file (0600) with the given content.
private() { (umask 077; printf '%s' "$2" > "$1"); chmod 600 "$1"; }

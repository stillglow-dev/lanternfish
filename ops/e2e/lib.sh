# Shared helpers for ops/e2e. Source it; do not run it.
set -euo pipefail
unset CDPATH # with it, cd can go elsewhere, and prints where it went
E2E_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
STAND_SRC="$(cd "$E2E_DIR/../stand" && pwd)"
LANTERNFISH_DATA="${LANTERNFISH_DATA:-$HOME/lanternfish-data}"
export LF_E2E_RUN="${LF_E2E_RUN:-$LANTERNFISH_DATA/tmp/e2e/run}"
PROJECT=lf-e2e
PORTS=(18300 18443 18444 18480)
DISK_MIN_GB="${LF_E2E_DISK_MIN_GB:-35}"

# The only way these scripts call compose: always project lf-e2e.
dc() { docker compose -p "$PROJECT" -f "$E2E_DIR/compose.yaml" "$@"; }

# What ops/stand's seed scripts need to drive this stand.
export STAND_SECRETS="$LF_E2E_RUN/secrets.env"
export STAND_WORK="$LF_E2E_RUN/work"
export STAND_GITEA_URL=http://127.0.0.1:18300
export STAND_GERRIT_URL=http://127.0.0.1:18480
export STAND_COMPOSE="docker compose -p $PROJECT -f $E2E_DIR/compose.yaml"

die() { echo "e2e: $*" >&2; exit 1; }
log() { echo "[$(date +%H:%M:%S)] e2e: $*" >&2; }

# Free space on /Users in whole GB.
free_gb() { df -g /Users | awk 'NR==2 {print $4}'; }

# A private file (0600) with the given content.
private() { (umask 077; printf '%s' "$2" > "$1"); chmod 600 "$1"; }

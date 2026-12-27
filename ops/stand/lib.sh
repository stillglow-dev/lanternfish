# Shared helpers for the stand scripts. Source it; do not run it.
unset CDPATH # with it, cd can go elsewhere, and prints where it went
STAND_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
# Overrides (ops/e2e sets them; the defaults are the Linux stand's):
#   STAND_SECRETS, STAND_WORK (paths), STAND_GITEA_URL, STAND_GITLAB_URL,
#   STAND_GERRIT_URL,
#   STAND_COMPOSE (a compose command prefix; container access then goes
#   through `$STAND_COMPOSE exec/restart <service>` instead of the fixed
#   stand-<service> container names).
SECRETS="${STAND_SECRETS:-$STAND_DIR/secrets.env}"
WORK="${STAND_WORK:-$STAND_DIR/work}"
GITEA="${STAND_GITEA_URL:-http://127.0.0.1:3000}"
GITLAB="${STAND_GITLAB_URL:-http://127.0.0.1:8929}"
GERRIT="${STAND_GERRIT_URL:-http://127.0.0.1:8080}"
BITBUCKET=http://127.0.0.1:7990

# Synthetic principals (all @example.test). Groups: see README.
STAND_USERS=(alice bob carol dave erin frank)
STAND_GROUPS=(core web contractors)
group_members() { case "$1" in
  core) echo alice bob ;; web) echo carol dave frank ;; contractors) echo erin frank ;;
  *) return 1 ;; esac; }

die() { echo "error: $*" >&2; exit 1; }
log() { echo "[$(date +%H:%M:%S)] $*" >&2; }

load_secrets() {
  [ -f "$SECRETS" ] || die "missing $SECRETS; run gen-secrets.sh"
  set -a; . "$SECRETS"; set +a
}

# Prints matching benchmark processes; exit status 0 means a benchmark is running.
# The bracket patterns keep pgrep from matching this check's own command line, and
# -f is needed because comm is cut to 15 characters ("lanternfish-ben").
bench_running() {
  local out
  out="$( { pgrep -af '[l]anternfish-bench|[z]oekt-webserver|[z]oekt-index|[l]anternfish-oracle'
            pgrep -ax rg; pgrep -ax ggrep; } 2>/dev/null )"
  [ -n "$out" ] && { echo "$out" | cut -c1-120; return 0; }
  return 1
}

# Gerrit prefixes JSON with )]}' to stop XSSI; strip it.
gerrit_json() { sed '1{/^)]}'"'"'$/d;}'; }

# `stand_exec [-u user] <service> cmd...`: run a command in a stand container.
stand_exec() {
  local u=(); [ "${1:-}" = -u ] && { u=(-u "$2"); shift 2; }
  local svc="$1"; shift
  if [ -n "${STAND_COMPOSE:-}" ]; then $STAND_COMPOSE exec -T ${u[@]+"${u[@]}"} "$svc" "$@"
  else docker exec ${u[@]+"${u[@]}"} "stand-$svc" "$@"; fi
}
stand_restart() { # <service>
  if [ -n "${STAND_COMPOSE:-}" ]; then $STAND_COMPOSE restart "$1" >/dev/null
  else docker restart "stand-$1" >/dev/null; fi
}
# `with_userinfo <url> <user:password>`: the URL with credentials in it (git push).
with_userinfo() { echo "${1/:\/\//://$2@}"; }

compose() { docker compose -f "$STAND_DIR/compose.yaml" --env-file "$SECRETS" "$@"; }

#!/usr/bin/env bash
# Seeds Gitea through its API. Idempotent (409/422 "already exists" is accepted).
# Model: org `acme` (visibility limited = signed-in users only) holds the private
# repos plus handbook/monorepo as public-in-limited-org (= "internal"); org
# `acme-oss` (public) holds oss-tool. Groups are acme teams with read access.
set -euo pipefail
. "$(dirname "$0")/lib.sh"
load_secrets
ADMIN=stadmin
REPOS="$WORK/repos"; [ -d "$REPOS" ] || "$STAND_DIR/make-repos.sh" >/dev/null

stand_exec -u git gitea gitea admin user create --admin --username "$ADMIN" \
  --password "$GITEA_ADMIN_PASSWORD" --email "$ADMIN@example.test" \
  --must-change-password=false 2>&1 | grep -v "already exists" || true

api() { # method path [json] -> body on stdout; fails on non-2xx except 409/422
  local code body; body="$(mktemp)"
  code=$(curl -sS -o "$body" -w '%{http_code}' -u "$ADMIN:$GITEA_ADMIN_PASSWORD" \
    -X "$1" -H 'Content-Type: application/json' ${3:+--data "$3"} "$GITEA/api/v1$2")
  case "$code" in 2*|409|422) cat "$body"; rm -f "$body" ;;
    *) echo "gitea $1 $2 -> $code: $(cat "$body")" >&2; rm -f "$body"; return 1 ;; esac
}
owner() { [ "$1" = oss-tool ] && echo acme-oss || echo acme; }

for u in "${STAND_USERS[@]}"; do
  api POST /admin/users "{\"username\":\"$u\",\"email\":\"$u@example.test\",\"password\":\"$STAND_USER_PASSWORD\",\"must_change_password\":false,\"source_id\":0,\"login_name\":\"$u\"}" >/dev/null
done
api POST /orgs '{"username":"acme","visibility":"limited"}' >/dev/null
api POST /orgs '{"username":"acme-oss","visibility":"public"}' >/dev/null

# repo -> private?
for r in core-api web-app shared-lib ops-secrets legacy handbook monorepo oss-tool; do
  case "$r" in handbook|monorepo|oss-tool) priv=false ;; *) priv=true ;; esac
  api POST "/orgs/$(owner "$r")/repos" "{\"name\":\"$r\",\"private\":$priv,\"auto_init\":false,\"default_branch\":\"main\"}" >/dev/null
  # Enforce visibility in case the repo already existed.
  api PATCH "/repos/$(owner "$r")/$r" "{\"private\":$priv}" >/dev/null
  git -C "$REPOS/$r" push -q --force "$(with_userinfo "$GITEA" "$ADMIN:$GITEA_ADMIN_PASSWORD")/$(owner "$r")/$r.git" \
    'refs/heads/*:refs/heads/*' 'refs/tags/*:refs/tags/*'
done

UNITS='"units_map":{"repo.code":"read","repo.issues":"read","repo.pulls":"read","repo.releases":"read","repo.wiki":"read"}'
team_repos() { case "$1" in core) echo core-api shared-lib ;; web) echo web-app shared-lib ;; contractors) ;; esac; }
for g in "${STAND_GROUPS[@]}"; do
  id=$(api GET "/orgs/acme/teams/search?q=$g" | jq -r --arg g "$g" '.data[]? | select(.name==$g) | .id' | sed -n 1p)
  if [ -z "$id" ]; then
    id=$(api POST /orgs/acme/teams "{\"name\":\"$g\",\"permission\":\"read\",\"includes_all_repositories\":false,$UNITS}" | jq -r .id)
  fi
  for u in $(group_members "$g"); do api PUT "/teams/$id/members/$u" >/dev/null; done
  for r in $(team_repos "$g"); do api PUT "/teams/$id/repos/acme/$r" >/dev/null; done
done
# User-level grant: dave reads ops-secrets as a collaborator.
api PUT /repos/acme/ops-secrets/collaborators/dave '{"permission":"read"}' >/dev/null
log "gitea seeded"

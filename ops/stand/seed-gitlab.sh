#!/usr/bin/env bash
# Seeds GitLab CE through its API. Idempotent.
# Model: group `acme` (public) holds all projects with per-project visibility;
# groups core/web/contractors (private) are "teams" that projects are shared with
# (Reporter = read). ops-secrets has a direct project membership for dave.
# GitLab read access is repo-level only (protected branches gate writes, not reads).
set -euo pipefail
. "$(dirname "$0")/lib.sh"
load_secrets
REPOS="$WORK/repos"; [ -d "$REPOS" ] || "$STAND_DIR/make-repos.sh" >/dev/null

if [ -z "${GITLAB_SEED_TOKEN:-}" ]; then
  log "creating root API token via gitlab-rails runner (about a minute)"
  tok=$(stand_exec gitlab gitlab-rails runner '
    u = User.find_by_username("root")
    a = { scopes: [:api, :sudo, :read_repository, :write_repository], name: "stand-seed", expires_at: 60.days.from_now }
    if PersonalAccessToken.column_names.include?("organization_id")
      a[:organization_id] = (u.try(:organization_id) || Organizations::Organization.first.id)
    end
    t = u.personal_access_tokens.build(a); t.save!; puts "TOKEN=#{t.token}"' | sed -n 's/^TOKEN=//p')
  [ -n "$tok" ] || die "could not create GitLab token"
  echo "GITLAB_SEED_TOKEN=$tok" >> "$SECRETS"; GITLAB_SEED_TOKEN=$tok
fi

api() { # method path [json]
  local code body; body="$(mktemp)"
  code=$(curl -sS -o "$body" -w '%{http_code}' -H "PRIVATE-TOKEN: $GITLAB_SEED_TOKEN" \
    -X "$1" -H 'Content-Type: application/json' ${3:+--data "$3"} "$GITLAB/api/v4$2")
  case "$code" in 2*|409) cat "$body"; rm -f "$body" ;;
    400) if grep -qiE 'already|taken|exists' "$body"; then cat "$body"; rm -f "$body"
         else echo "gitlab $1 $2 -> 400: $(cat "$body")" >&2; rm -f "$body"; return 1; fi ;;
    *) echo "gitlab $1 $2 -> $code: $(cat "$body")" >&2; rm -f "$body"; return 1 ;; esac
}
enc() { jq -rn --arg s "$1" '$s|@uri'; }
uid() { api GET "/users?username=$1" | jq -r '.[0].id'; }
gid() { api GET "/groups/$(enc "$1")" | jq -r .id; }
pid() { api GET "/projects/$(enc "acme/$1")" | jq -r .id; }

api PUT "/application/settings?signup_enabled=false" >/dev/null
for u in "${STAND_USERS[@]}"; do
  api POST /users "{\"username\":\"$u\",\"name\":\"$u\",\"email\":\"$u@example.test\",\"password\":\"$STAND_USER_PASSWORD\",\"skip_confirmation\":true}" >/dev/null
done
api POST /groups '{"name":"acme","path":"acme","visibility":"public"}' >/dev/null
for g in "${STAND_GROUPS[@]}"; do
  api POST /groups "{\"name\":\"$g\",\"path\":\"$g\",\"visibility\":\"private\"}" >/dev/null
  for u in $(group_members "$g"); do
    api POST "/groups/$(gid "$g")/members" "{\"user_id\":$(uid "$u"),\"access_level\":20}" >/dev/null
  done
done
ACME=$(gid acme)
for r in core-api web-app shared-lib ops-secrets legacy handbook monorepo oss-tool; do
  case "$r" in handbook|monorepo) vis=internal ;; oss-tool) vis=public ;; *) vis=private ;; esac
  api POST /projects "{\"name\":\"$r\",\"path\":\"$r\",\"namespace_id\":$ACME,\"visibility\":\"$vis\",\"initialize_with_readme\":false}" >/dev/null
  api PUT "/projects/$(pid "$r")" "{\"visibility\":\"$vis\"}" >/dev/null
  git -C "$REPOS/$r" push -q "$(with_userinfo "$GITLAB" "root:$GITLAB_SEED_TOKEN")/acme/$r.git" \
    'refs/heads/*:refs/heads/*' 'refs/tags/*:refs/tags/*'
done
share() { api POST "/projects/$(pid "$1")/share" "{\"group_id\":$(gid "$2"),\"group_access\":20}" >/dev/null; }
share core-api core; share web-app web; share shared-lib core; share shared-lib web
api POST "/projects/$(pid ops-secrets)/members" "{\"user_id\":$(uid dave),\"access_level\":20}" >/dev/null
log "gitlab seeded"

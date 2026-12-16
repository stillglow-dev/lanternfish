#!/usr/bin/env bash
# Seeds GitLab with ops/stand/seed-gitlab.sh (ground truth ops/stand/expected.tsv),
# then the GitLab-only extras of GL§14.1 that a CE API can create, and writes
# into $LF_E2E_GITLAB_RUN (all 0600):
#   gitlab.token  a PAT of the dedicated sync administrator `lfsync` (no
#                 memberships) with read_api, read_repository and sudo
#   accounts.tsv  gitlab<TAB>username<TAB>numeric user id
# Not creatable on CE through the API, so left to the fixture: a custom role
# (Ultimate), a locked account, a membership whose expiry is in the past.
. "$(dirname "$0")/lib.sh"
[ -f "$STAND_SECRETS" ] || die "run up.sh first"
"$STAND_SRC/seed-gitlab.sh"
set -a; . "$STAND_SECRETS"; set +a
G="$STAND_GITLAB_URL/api/v4"
api() { # method path [json]
  curl -fsS -H "PRIVATE-TOKEN: $GITLAB_SEED_TOKEN" -H 'Content-Type: application/json' \
    -X "$1" ${3:+--data "$3"} "$G$2"
}
enc() { jq -rn --arg s "$1" '$s|@uri'; }
uid() { api GET "/users?username=$1" | jq -er '.[0].id'; }
pid() { api GET "/projects/$(enc "acme/$1")" | jq -er .id; }
user() { # name [extra json fields]
  local n="$1" extra="${2:-}"
  [ "$(api GET "/users?username=$n" | jq length)" -gt 0 ] && return 0
  api POST /users "{\"username\":\"$n\",\"name\":\"$n\",\"email\":\"$n@example.test\",\"password\":\"$STAND_USER_PASSWORD\",\"skip_confirmation\":true${extra:+,$extra}}" >/dev/null
}
project() { # name visibility [extra json fields]
  local acme; acme=$(api GET /groups/acme | jq -er .id)
  api GET "/projects/$(enc "acme/$1")" >/dev/null 2>&1 && return 0
  api POST /projects "{\"name\":\"$1\",\"path\":\"$1\",\"namespace_id\":$acme,\"visibility\":\"$2\",\"initialize_with_readme\":true${3:+,$3}}" >/dev/null
}
add() { # project user level [expires_at]; an existing membership is kept
  local p u; p=$(pid "$1"); u=$(uid "$2")
  api GET "/projects/$p/members/$u" >/dev/null 2>&1 && return 0
  api POST "/projects/$p/members" "{\"user_id\":$u,\"access_level\":$3${4:+,\"expires_at\":\"$4\"}}" >/dev/null
}

user xavier '"external":true'
user mallory; user dee
user lfsync '"admin":true'
# GitLab refuses a merge-request or CI level above the repository's, so
# those move with repository_access_level.
project docs-site public '"repository_access_level":"private","merge_requests_access_level":"private","builds_access_level":"private"'
project dark private '"repository_access_level":"disabled","merge_requests_access_level":"disabled","builds_access_level":"disabled"'
project attic private
project doomed private
project roles private
add docs-site alice 20; add docs-site erin 10
add dark alice 20
add attic bob 30
add roles carol 15; add roles dave 10; add roles frank 25; add roles mallory 30
add roles bob 30 2099-01-01; add roles xavier 20
# F7 as measured on 19.6.2 (live run): Guests on a
# members-only repository of a public (docs-site) and an internal
# (docs-int) project, and an external Guest on an internal project (wiki,
# and docs-int: members-only, D45.1).
project docs-int internal '"repository_access_level":"private","merge_requests_access_level":"private","builds_access_level":"private"'
project wiki internal
add docs-site xavier 10; add docs-int erin 10; add wiki xavier 10
add docs-int xavier 10
# Merge requests on monorepo: one from its own dev branch, one from a
# private fork in root's namespace (forks are never sources, F24).
mono=$(pid monorepo)
[ "$(api GET "/projects/$mono/merge_requests?state=opened&source_branch=dev" | jq length)" != 0 ] ||
  api POST "/projects/$mono/merge_requests" '{"source_branch":"dev","target_branch":"main","title":"same-project"}' >/dev/null
if ! api GET "/projects/$(enc root/monorepo-fork)" >/dev/null 2>&1; then
  api POST "/projects/$mono/fork" '{"path":"monorepo-fork","name":"monorepo-fork","namespace_path":"root","visibility":"private"}' >/dev/null
fi
fid=$(api GET "/projects/$(enc root/monorepo-fork)" | jq -er .id)
for _ in $(seq 60); do
  [ "$(api GET "/projects/$fid" | jq -r .import_status)" = finished ] && break; sleep 2
done
[ "$(api GET "/projects/$fid" | jq -r .import_status)" = finished ] || die "fork of monorepo did not finish"
[ "$(api GET "/projects/$mono/merge_requests?state=opened" | jq --argjson f "$fid" '[.[]|select(.source_project_id==$f)]|length')" != 0 ] ||
  api POST "/projects/$fid/merge_requests" "{\"source_branch\":\"release/1.0\",\"target_branch\":\"main\",\"target_project_id\":$mono,\"title\":\"from fork\"}" >/dev/null
# State changes are not idempotent on GitLab (a second archive answers 400),
# so each checks first, and a real failure stops the seed.
[ "$(api GET "/projects/$(pid attic)" | jq -r .archived)" = true ] ||
  api POST "/projects/$(pid attic)/archive" >/dev/null
st() { api GET "/users/$(uid "$1")" | jq -r .state; }
[ "$(st mallory)" = blocked ] || api POST "/users/$(uid mallory)/block" >/dev/null
[ "$(st dee)" = deactivated ] || api POST "/users/$(uid dee)/deactivate" >/dev/null
# Pending deletion (delayed, F25). Seen on 19.6.2: once marked, the project
# is renamed acme/doomed-deletion_scheduled-<id> and the old path answers
# 301, so test the marker, not the path.
if ! api GET "/projects?search=doomed" |
     jq -e 'any(.[]; .marked_for_deletion_on != null)' >/dev/null; then
  add doomed carol 30   # a plain member: her Sudo listing still names it
  api DELETE "/projects/$(pid doomed)" >/dev/null
fi

if [ ! -s "$LF_E2E_GITLAB_RUN/gitlab.token" ]; then
  tok=$(dc exec -T gitlab gitlab-rails runner '
    u = User.find_by_username("lfsync")
    a = { scopes: [:read_api, :read_repository, :sudo], name: "lf-sync", expires_at: 30.days.from_now }
    if PersonalAccessToken.column_names.include?("organization_id")
      a[:organization_id] = (u.try(:organization_id) || Organizations::Organization.first.id)
    end
    t = u.personal_access_tokens.build(a); t.save!; puts "TOKEN=#{t.token}"' | sed -n 's/^TOKEN=//p')
  [ -n "$tok" ] || die "could not create the lfsync token"
  private "$LF_E2E_GITLAB_RUN/gitlab.token" "$tok"
fi
out=""
for u in root alice bob carol dave erin frank xavier mallory dee lfsync; do
  out+="gitlab	$u	$(uid "$u")"$'\n'
done
private "$LF_E2E_GITLAB_RUN/accounts.tsv" "$out"
log "seeded; account ids in $LF_E2E_GITLAB_RUN/accounts.tsv"

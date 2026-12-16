#!/usr/bin/env bash
# Seeds the e2e stand with ops/stand's scripts (users, groups, repos and
# permission rules of ops/stand/README.md; ground truth ops/stand/expected.tsv),
# then writes what the daemon needs into $LF_E2E_RUN (all 0600):
#   gitea.token   a full-scope token of the Gitea site admin `stadmin`
#   gerrit.token  the Gerrit admin's HTTP password (auth token)
#   accounts.tsv  host<TAB>username<TAB>stable account id
. "$(dirname "$0")/lib.sh"
[ -f "$STAND_SECRETS" ] || die "run up.sh first"
"$STAND_SRC/seed-gitea.sh"
"$STAND_SRC/seed-gerrit.sh"
set -a; . "$STAND_SECRETS"; set +a

if [ ! -s "$LF_E2E_RUN/gitea.token" ]; then
  body=$(curl -fsS -u "stadmin:$GITEA_ADMIN_PASSWORD" -H 'Content-Type: application/json' \
    -X POST --data "{\"name\":\"lf-e2e-sync-$RANDOM\",\"scopes\":[\"all\"]}" \
    "$STAND_GITEA_URL/api/v1/users/stadmin/tokens") || die "gitea: creating the sync token failed"
  private "$LF_E2E_RUN/gitea.token" "$(jq -r .sha1 <<<"$body")"
fi
private "$LF_E2E_RUN/gerrit.token" "$GERRIT_ADMIN_PASSWORD"

out=""
for u in alice bob carol dave erin frank; do
  gid=$(curl -fsS -H "Authorization: token $(cat "$LF_E2E_RUN/gitea.token")" \
    "$STAND_GITEA_URL/api/v1/users/$u" | jq -er .id) || die "gitea: no id for $u"
  rid=$(curl -fsS -u "admin:$GERRIT_ADMIN_PASSWORD" "$STAND_GERRIT_URL/a/accounts/$u" \
    | sed '1{/^)]}'"'"'$/d;}' | jq -er ._account_id) || die "gerrit: no id for $u"
  out+="gitea	$u	$gid"$'\n'"gerrit	$u	$rid"$'\n'
done
private "$LF_E2E_RUN/accounts.tsv" "$out"
log "seeded; account ids in $LF_E2E_RUN/accounts.tsv"

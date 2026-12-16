#!/usr/bin/env bash
# Seeds Gerrit through its REST API. Idempotent.
# The image runs auth.type = DEVELOPMENT_BECOME_ANY_ACCOUNT and its init step
# already creates account 1000000 (username `admin`, in Administrators). We sign in
# as it through the dev login servlet (GET /login/?account_id=1000000 sets the
# GerritAccount and XSRF_TOKEN cookies), set a fixed HTTP password with the REST API
# (PUT /accounts/self/password.http, X-Gerrit-Auth header), then use /a/ (basic auth).
# Permission cases (see README): All-Projects grants Read refs/* to Registered
# Users (inherited rule; Anonymous read removed); private projects DENY that and
# ALLOW one group; monorepo has a DENY and a BLOCK for contractors on branches;
# monorepo-child tries to override the parent's BLOCK.
set -euo pipefail
. "$(dirname "$0")/lib.sh"
load_secrets
REPOS="$WORK/repos"; [ -d "$REPOS" ] || "$STAND_DIR/make-repos.sh" >/dev/null
AUTH="admin:$GERRIT_ADMIN_PASSWORD"

api() { # method path [json]  (path under /a)
  local code body; body="$(mktemp)"
  code=$(curl -sS -o "$body" -w '%{http_code}' -u "$AUTH" -X "$1" \
    -H 'Content-Type: application/json' ${3:+--data "$3"} "$GERRIT/a$2")
  case "$code" in 2*|409) gerrit_json < "$body"; rm -f "$body" ;;
    *) echo "gerrit $1 $2 -> $code: $(cat "$body")" >&2; rm -f "$body"; return 1 ;; esac
}

bootstrap_admin() {
  local jar xsrf; jar="$(mktemp)"
  curl -sS -o /dev/null -c "$jar" -b "$jar" "$GERRIT/login/?account_id=1000000"
  curl -sS -o /dev/null -c "$jar" -b "$jar" "$GERRIT/"
  xsrf=$(awk '$6=="XSRF_TOKEN"{print $7}' "$jar")
  [ -n "$xsrf" ] || die "gerrit dev login as account 1000000 gave no XSRF_TOKEN cookie"
  local self; self=$(curl -sS -b "$jar" "$GERRIT/accounts/self" | gerrit_json)
  [ "$(jq -r .username <<<"$self")" = admin ] \
    || die "gerrit account 1000000 is not username admin: $self"
  curl -sS -b "$jar" "$GERRIT/accounts/self/groups" | gerrit_json \
    | jq -e 'any(.[]; .name == "Administrators")' >/dev/null \
    || die "gerrit account 1000000 is not in Administrators"
  curl -sS -f -o /dev/null -b "$jar" -H "X-Gerrit-Auth: $xsrf" -H 'Content-Type: application/json' \
    -X PUT --data "{\"http_password\":\"$GERRIT_ADMIN_PASSWORD\"}" "$GERRIT/accounts/self/password.http" \
    || die "gerrit: setting the admin HTTP password failed"
  rm -f "$jar"
}
# Gerrit validates emails against the public TLD list, which lacks the reserved
# .test TLD ("400 invalid email address"); sendemail.allowTLD adds it. Needs a restart.
if [ "$(stand_exec gerrit git config -f /var/gerrit/etc/gerrit.config --get sendemail.allowTLD || true)" != test ]; then
  log "gerrit: sendemail.allowTLD = test, restarting"
  stand_exec gerrit git config -f /var/gerrit/etc/gerrit.config sendemail.allowTLD test
  stand_restart gerrit
  for _ in $(seq 100); do
    [ "$(curl -s -o /dev/null -w '%{http_code}' "$GERRIT/config/server/version")" = 200 ] && break; sleep 3
  done
fi
if [ "$(curl -s -o /dev/null -w '%{http_code}' -u "$AUTH" "$GERRIT/a/accounts/self")" != 200 ]; then
  log "bootstrapping gerrit admin"; bootstrap_admin
fi

for u in "${STAND_USERS[@]}"; do
  api PUT "/accounts/$u" "{\"name\":\"$u\",\"email\":\"$u@example.test\",\"http_password\":\"$STAND_USER_PASSWORD\"}" >/dev/null
  api PUT "/accounts/$u/emails/$u@example.test" '{"preferred":true,"no_confirmation":true}' >/dev/null
  # Gerrit 3.15 stores HTTP passwords as auth tokens: a second PUT password.http fails
  # with "token with id default already exists", so set it only when it does not work.
  [ "$(curl -s -o /dev/null -w '%{http_code}' -u "$u:$STAND_USER_PASSWORD" "$GERRIT/a/accounts/self")" = 200 ] \
    || { curl -s -o /dev/null -u "$AUTH" -X DELETE "$GERRIT/a/accounts/$u/tokens/default"
         api PUT "/accounts/$u/password.http" "{\"http_password\":\"$STAND_USER_PASSWORD\"}" >/dev/null; }
done
members_json() { printf '%s\n' "$@" | jq -R . | jq -sc '{members: .}'; }
for g in "${STAND_GROUPS[@]}" only-dave; do
  if [ "$g" = only-dave ]; then m=dave; else m=$(group_members "$g"); fi
  api PUT "/groups/$g" '{}' >/dev/null
  api POST "/groups/$g/members.add" "$(members_json $m)" >/dev/null
done
guuid() { api GET "/groups/$1" | jq -r .id; }
ADM=$(guuid Administrators); REG=global:Registered-Users; ANON=global:Anonymous-Users
CORE=$(guuid core); WEB=$(guuid web); CON=$(guuid contractors); DAVE=$(guuid only-dave)

rule() { jq -nc --arg g "$1" --arg a "$2" '{($g): {action: $a}}'; }
access() { api POST "/projects/$1/access" "$2" >/dev/null; }

# All-Projects: Registered Users read everything (the inherited rule); no anonymous
# read; Administrators may push the synthetic history (forged committer, tags).
# The 3.15 default All-Projects grants Read to Anonymous Users on refs/heads/* and
# refs/meta/version (not refs/*). Every user is a member of Anonymous Users, so a
# project-level DENY for Registered Users revokes neither grant. The refs/heads/*
# one leaks branches; the refs/meta/version one makes every project "readable"
# (ls-remote succeeds with no refs, GET /projects/<name> returns it). Remove both.
access All-Projects "$(jq -nc --arg adm "$ADM" --arg reg "$REG" --arg anon "$ANON" '
  def allow($g): {rules: {($g): {action: "ALLOW"}}};
  def noanon: {permissions: {read: {rules: {($anon): {}}}}};
  { remove: {"refs/*": noanon, "refs/heads/*": noanon, "refs/meta/version": noanon},
    add: {"refs/*": {permissions: {
      read: {rules: {($reg): {action: "ALLOW"}, ($adm): {action: "ALLOW"}}},
      push: allow($adm), create: allow($adm), createTag: allow($adm),
      forgeAuthor: allow($adm), forgeCommitter: allow($adm), pushMerge: allow($adm) }}}}')"

project() { # name parent
  api PUT "/projects/$1" "{\"parent\":\"$2\",\"create_empty_commit\":false}" >/dev/null
  git -C "$REPOS/$1" push -q "$(with_userinfo "$GERRIT" "$AUTH")/a/$1" \
    'refs/heads/*:refs/heads/*' 'refs/tags/*:refs/tags/*'
  api PUT "/projects/$1/HEAD" '{"ref":"refs/heads/main"}' >/dev/null
}
for r in core-api web-app shared-lib ops-secrets legacy handbook oss-tool monorepo; do project "$r" All-Projects; done
project monorepo-child monorepo

# Private projects: a project-level DENY for Registered Users cancels the inherited
# ALLOW for that group; ALLOW in the same section re-grants named groups.
private() { # project group-uuids...
  local p="$1"; shift
  access "$p" "$(jq -nc --arg reg "$REG" --arg adm "$ADM" --args '
    {add: {"refs/*": {permissions: {read: {rules: (
      {($reg): {action: "DENY"}, ($adm): {action: "ALLOW"}} +
      ([$ARGS.positional[] | {(.): {action: "ALLOW"}}] | add // {}) )}}}}}' "$@")"
}
private core-api "$CORE"
private web-app "$WEB"
private shared-lib "$CORE" "$WEB"
private ops-secrets "$DAVE"      # user-level grant (Gerrit grants only to groups)
private legacy
access oss-tool "$(jq -nc --arg a "$ANON" '{add: {"refs/*": {permissions: {read: {rules: {($a): {action: "ALLOW"}}}}}}}')"

# monorepo: DENY contractors on secret (does NOT hide it: Registered Users still
# grants it, DENY only revokes the same group's grant); BLOCK contractors on
# release/* (hides it, and no child can override it).
access monorepo "$(jq -nc --arg c "$CON" '{add: {
  "refs/heads/secret":    {permissions: {read: {rules: {($c): {action: "DENY"}}}}},
  "refs/heads/release/*": {permissions: {read: {rules: {($c): {action: "BLOCK"}}}}} }}')"
# monorepo-child: an ALLOW for contractors that must NOT beat the parent's BLOCK.
access monorepo-child "$(jq -nc --arg c "$CON" '{add: {
  "refs/heads/release/*": {permissions: {read: {rules: {($c): {action: "ALLOW"}}}}} }}')"
log "gerrit seeded"

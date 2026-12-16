#!/usr/bin/env bash
# Checks expected.tsv against each host, acting as each synthetic principal.
#   verify.sh [gitea] [gitlab] [gerrit]     (default: all three)
# gitea/gitlab: admin token + Sudo header (impersonation), anonymous = no auth.
# gerrit: `git ls-remote` with each user's HTTP password (the ground truth for
# ref visibility, tags included), cross-checked with check.access for branches.
# Prints a matrix (Y = can read, . = cannot, ! = mismatch) and exits 1 on any mismatch.
set -euo pipefail
. "$(dirname "$0")/lib.sh"
load_secrets
HOSTS=("$@"); [ ${#HOSTS[@]} -gt 0 ] || HOSTS=(gitea gitlab gerrit)
PRINCIPALS=("${STAND_USERS[@]}" anonymous)
# bash 3.2 (macOS /bin/bash) enters an EXIT trap with $?=0 after a set -u abort and exits 0;
# `finished` is set as the last line of the normal path so the trap can tell.
finished=0
cleanup() { local rc=$?; rm -rf "$LS"; [ "$finished" = 1 ] || exit $(( rc ? rc : 2 )); }
mkdir -p "$WORK"; LS="$(mktemp -d)"; trap cleanup EXIT
fails=0

http() { curl -s -o /dev/null -w '%{http_code}' "$@"; }
enc() { jq -rn --arg s "$1" '$s|@uri'; }

can_gitea() { # repo ref principal
  local o=acme; [ "$1" = oss-tool ] && o=acme-oss
  local path="/repos/$o/$1"
  case "$2" in '*') ;; refs/heads/*) path+="/branches/${2#refs/heads/}" ;; refs/tags/*) path+="/tags/${2#refs/tags/}" ;; esac
  local a=(); [ "$3" = anonymous ] || a=(-u "stadmin:$GITEA_ADMIN_PASSWORD" -H "Sudo: $3")
  [ "$(http "${a[@]}" "$GITEA/api/v1$path")" = 200 ]
}
can_gitlab() {
  local path="/projects/$(enc "acme/$1")"
  case "$2" in '*') ;; refs/heads/*) path+="/repository/branches/$(enc "${2#refs/heads/}")" ;;
    refs/tags/*) path+="/repository/tags/$(enc "${2#refs/tags/}")" ;; esac
  local a=(); [ "$3" = anonymous ] || a=(-H "PRIVATE-TOKEN: $GITLAB_SEED_TOKEN" -H "Sudo: $3")
  [ "$(http "${a[@]}" "$GITLAB/api/v4$path")" = 200 ]
}
gerrit_ls() { # repo principal -> cached ls-remote output, file absent if the repo is hidden
  local f="$LS/$1.$2"
  if [ ! -e "$f.done" ]; then
    local url="http://127.0.0.1:8080/a/$1"
    [ "$2" = anonymous ] && url="http://127.0.0.1:8080/$1" || url="http://$2:$STAND_USER_PASSWORD@127.0.0.1:8080/a/$1"
    GIT_TERMINAL_PROMPT=0 git ls-remote "$url" > "$f" 2>/dev/null || rm -f "$f"
    touch "$f.done"
  fi
  [ -e "$f" ] && cat "$f"
}
can_gerrit() {
  local out; out="$(gerrit_ls "$1" "$3")" || return 1
  [ "$2" = '*' ] && return 0
  printf '%s\n' "$out" | awk -v r="$2" '$2==r || $2==r"^{}" {f=1} END {exit !f}'
}
gerrit_check_access() { # repo ref user -> 200/403/...
  curl -s -u "admin:$GERRIT_ADMIN_PASSWORD" \
    "$GERRIT/a/projects/$(enc "$1")/check.access?account=$3&perm=read&ref=$(enc "$2")" | gerrit_json | jq -r .status
}

for h in "${HOSTS[@]}"; do
  out="$WORK/verify-$h.tsv"; : > "$out"
  printf '\n== %s\n%-34s' "$h" "repo@ref"; printf ' %-6s' "${PRINCIPALS[@]}"; echo
  while IFS=$'\t' read -r hosts repo ref readers; do
    [[ -z "$hosts" || "$hosts" == \#* ]] && continue
    [[ "$hosts" == all || ",$hosts," == *",$h,"* ]] || continue
    printf '%-34s' "$repo@${ref#refs/}"
    for p in "${PRINCIPALS[@]}"; do
      exp=0; [[ ",$readers," == *",$p,"* ]] && exp=1
      act=0; "can_$h" "$repo" "$ref" "$p" && act=1
      mark=.; [ $act = 1 ] && mark=Y; [ $act = $exp ] || { mark='!'; fails=$((fails + 1)); }
      note=
      if [ "$h" = gerrit ] && [[ "$ref" == refs/heads/* ]] && [ "$p" != anonymous ]; then
        ca=$(gerrit_check_access "$repo" "$ref" "$p" 2>/dev/null) || ca=err
        { [ "$ca" = 200 ] && [ $act = 0 ]; } || { [ "$ca" != 200 ] && [ $act = 1 ]; } && { note="check.access=$ca"; mark="${mark}*"; }
      fi
      printf ' %-6s' "$mark"
      printf '%s\t%s\t%s\t%s\t%s\t%s\t%s\n' "$h" "$repo" "$ref" "$p" "$exp" "$act" "$note" >> "$out"
    done; echo
  done < "$STAND_DIR/expected.tsv"
done
echo; echo "legend: Y read, . no read, ! mismatch with expected.tsv, * ls-remote and check.access disagree"
echo "details: $WORK/verify-<host>.tsv (host repo ref principal expected actual note)"
finished=1
[ $fails = 0 ] && echo "verify: all cells match" || { echo "verify: $fails mismatches"; exit 1; }

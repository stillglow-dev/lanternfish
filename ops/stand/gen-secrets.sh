#!/usr/bin/env bash
# Creates secrets.env with random passwords if it does not exist. Idempotent.
set -euo pipefail
. "$(dirname "$0")/lib.sh"
[ -f "$SECRETS" ] && { echo "$SECRETS exists; leaving it"; exit 0; }
rnd() { openssl rand -base64 32 | tr -dc 'A-Za-z0-9' | head -c 24; }
umask 077
{
  echo "GITLAB_ROOT_PASSWORD=Gl-$(rnd)"
  echo "GITEA_ADMIN_PASSWORD=Gt-$(rnd)"
  echo "GERRIT_ADMIN_PASSWORD=$(rnd)"
  echo "BITBUCKET_DB_PASSWORD=$(rnd)"
  echo "STAND_USER_PASSWORD=Su-$(rnd)"
} > "$SECRETS"
chmod 600 "$SECRETS"
echo "wrote $SECRETS"

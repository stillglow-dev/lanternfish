#!/usr/bin/env bash
# Starts GitLab CE and its TLS front: preconditions, port checks, per-run
# secrets and CA under $LF_E2E_GITLAB_RUN, `compose up --pull never`, health.
#   up.sh [timeout_s]   (GitLab takes several minutes to become ready)
. "$(dirname "$0")/lib.sh"
T="${1:-1200}"
preflight || die "preconditions failed; nothing started"
for p in "${PORTS[@]}"; do
  ! lsof -nP -iTCP:"$p" -sTCP:LISTEN >/dev/null 2>&1 || die "port $p is in use"
done
mkdir -p "$LF_E2E_GITLAB_RUN/tls" "$STAND_WORK"
chmod 700 "$LF_E2E_GITLAB_RUN"
STAND_SECRETS="$STAND_SECRETS" "$STAND_SRC/gen-secrets.sh" >/dev/null
set -a; . "$STAND_SECRETS"; set +a
for img in $(dc config --images); do
  docker image inspect "$img" >/dev/null 2>&1 || die "image $img missing: run ops/e2e-gitlab/pull.sh"
done

TLS="$LF_E2E_GITLAB_RUN/tls"
if [ ! -f "$TLS/leaf.pem" ]; then
  (umask 077
   openssl req -x509 -newkey rsa:2048 -nodes -days 2 -subj "/CN=lanternfish e2e-gitlab CA" \
     -keyout "$TLS/ca.key" -out "$TLS/ca.pem" \
     -addext basicConstraints=critical,CA:TRUE -addext keyUsage=critical,keyCertSign,cRLSign 2>/dev/null
   openssl req -newkey rsa:2048 -nodes -subj "/CN=127.0.0.1" \
     -keyout "$TLS/leaf.key" -out "$TLS/leaf.csr" 2>/dev/null
   printf 'subjectAltName=IP:127.0.0.1,DNS:localhost\nbasicConstraints=CA:FALSE\nkeyUsage=digitalSignature,keyEncipherment\nextendedKeyUsage=serverAuth\n' > "$TLS/leaf.ext"
   openssl x509 -req -in "$TLS/leaf.csr" -CA "$TLS/ca.pem" -CAkey "$TLS/ca.key" -CAcreateserial \
     -days 2 -extfile "$TLS/leaf.ext" -out "$TLS/leaf.pem" 2>/dev/null)
  rm -f "$TLS/ca.key" "$TLS/leaf.csr" "$TLS/leaf.ext" "$TLS/ca.srl"
  chmod 644 "$TLS/leaf.key" "$TLS/leaf.pem" "$TLS/ca.pem"
fi

started=$SECONDS
dc up -d --pull never
end=$((SECONDS + T))
# No `curl | grep` here: under pipefail, curl -f exits 22 on the very 401
# the second probe waits for, and grep -q can SIGPIPE curl, so a pipeline
# never reports success. Compare captured output instead.
ready() { [[ "$(curl -fsS -m 5 "$STAND_GITLAB_URL/-/readiness" 2>/dev/null || true)" == *'"status":"ok"'* ]]; }
tls_up() { [ "$(curl -sS -m 5 --cacert "$TLS/ca.pem" https://127.0.0.1:18945/api/v4/version -o /dev/null -w '%{http_code}' 2>/dev/null || true)" = 401 ]; }
until ready; do
  [ $SECONDS -lt $end ] || die "gitlab not ready after ${T}s"
  sleep 10
done
until tls_up; do
  [ $SECONDS -lt $end ] || die "tls front not ready after ${T}s"
  sleep 3
done
log "up; time to ready $((SECONDS - started)) s"
dc stats --no-stream --format '{{.Name}} {{.MemUsage}}' >&2 || true

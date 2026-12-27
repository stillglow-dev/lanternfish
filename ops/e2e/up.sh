#!/usr/bin/env bash
# Starts the e2e stand (project lf-e2e): disk and port checks, per-run
# secrets and CA under $LF_E2E_RUN, `compose up --pull never`, health waits.
#   up.sh [timeout_s]
. "$(dirname "$0")/lib.sh"
T="${1:-600}"
command -v docker >/dev/null || die "docker not found"
docker info >/dev/null 2>&1 || die "docker is not reachable (start Docker Desktop)"
[ "$(free_gb)" -gt "$DISK_MIN_GB" ] || die "/Users has $(free_gb) GB free; need > $DISK_MIN_GB GB"
for p in "${PORTS[@]}"; do
  ! lsof -nP -iTCP:"$p" -sTCP:LISTEN >/dev/null 2>&1 || die "port $p is in use"
done
for img in $(dc config --images); do
  docker image inspect "$img" >/dev/null 2>&1 || die "image $img missing: run ops/e2e/pull.sh"
done

mkdir -p "$LF_E2E_RUN/tls" "$STAND_WORK"
chmod 700 "$LF_E2E_RUN"
"$STAND_SRC/gen-secrets.sh" >/dev/null

# Per-run CA and one leaf for 127.0.0.1 / localhost.
TLS="$LF_E2E_RUN/tls"
if [ ! -f "$TLS/leaf.pem" ]; then
  (umask 077
   openssl req -x509 -newkey rsa:2048 -nodes -days 2 -subj "/CN=lanternfish e2e CA" \
     -keyout "$TLS/ca.key" -out "$TLS/ca.pem" \
     -addext basicConstraints=critical,CA:TRUE -addext keyUsage=critical,keyCertSign,cRLSign 2>/dev/null
   openssl req -newkey rsa:2048 -nodes -subj "/CN=127.0.0.1" \
     -keyout "$TLS/leaf.key" -out "$TLS/leaf.csr" 2>/dev/null
   printf 'subjectAltName=IP:127.0.0.1,DNS:localhost\nbasicConstraints=CA:FALSE\nkeyUsage=digitalSignature,keyEncipherment\nextendedKeyUsage=serverAuth\n' > "$TLS/leaf.ext"
   openssl x509 -req -in "$TLS/leaf.csr" -CA "$TLS/ca.pem" -CAkey "$TLS/ca.key" -CAcreateserial \
     -days 2 -extfile "$TLS/leaf.ext" -out "$TLS/leaf.pem" 2>/dev/null)
  rm -f "$TLS/ca.key" "$TLS/leaf.csr" "$TLS/leaf.ext" "$TLS/ca.srl"
  # The proxy container reads the key as another uid; the run dir is 0700.
  chmod 644 "$TLS/leaf.key" "$TLS/leaf.pem" "$TLS/ca.pem"
fi

dc up -d --pull never
wait_for() { # name url pattern [curl args...]
  local name="$1" url="$2" pat="$3"; shift 3
  local end=$((SECONDS + T))
  until curl -fsS -m 5 "$@" "$url" 2>/dev/null | grep -E "$pat" >/dev/null; do
    [ $SECONDS -lt $end ] || die "$name not healthy after ${T}s"
    sleep 3
  done
  log "$name up"
}
wait_for gitea "$STAND_GITEA_URL/api/healthz" pass
wait_for gerrit "$STAND_GERRIT_URL/config/server/version" '"'
wait_for gitea-tls https://127.0.0.1:18443/api/healthz pass --cacert "$TLS/ca.pem"
wait_for gerrit-tls https://127.0.0.1:18444/config/server/version '"' --cacert "$TLS/ca.pem"

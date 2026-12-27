#!/usr/bin/env bash
# Static checks of ops/release/lanternfish.service (design notes, not
# published) in a throwaway container of the lanternfish image, so the
# binaries the unit names exist:
#
#   ops/release/check-unit.sh [--image lanternfish/daemon:TAG] [--max-exposure 2.0]
#
# Runs `systemd-analyze verify` and `systemd-analyze security --offline`
# (systemd is apt-installed into the throwaway container, which is removed)
# and fails above the exposure limit. No booted systemd is needed.
set -euo pipefail
unset CDPATH # with it, cd can go elsewhere, and prints where it went
ROOT="$(cd "$(dirname "$0")/../.." && pwd -P)"
IMAGE=lanternfish/daemon:smoke MAX=2.0
while [[ $# -gt 0 ]]; do
  case "$1" in
    --image) IMAGE="$2"; shift ;;
    --max-exposure) MAX="$2"; shift ;;
    *) echo "check-unit.sh: unknown argument $1" >&2; exit 2 ;;
  esac
  shift
done
case "$IMAGE" in lanternfish/*) ;; *) echo "check-unit.sh: only lanternfish/* images" >&2; exit 2 ;; esac

docker run --rm -i --user 0 --entrypoint bash -e MAX="$MAX" "$IMAGE" -c '
  set -euo pipefail
  apt-get update -qq >/dev/null
  DEBIAN_FRONTEND=noninteractive apt-get install -y -qq --no-install-recommends systemd >/dev/null
  useradd --system --no-create-home --shell /usr/sbin/nologin lanternfish 2>/dev/null || true
  cat >/etc/systemd/system/lanternfish.service
  install -d /etc/lanternfish
  echo "== $(systemctl --version | head -1)"
  echo "== systemd-analyze verify"
  rc=0
  out="$(systemd-analyze verify /etc/systemd/system/lanternfish.service 2>&1)" || rc=$?
  # verify prints nothing for a clean unit; any line is a finding.
  if [[ $rc -ne 0 || -n "$out" ]]; then echo "$out"; exit 1; fi
  echo "clean"
  echo "== systemd-analyze security --offline"
  systemd-analyze security --offline=yes --no-pager /etc/systemd/system/lanternfish.service | tee /tmp/sec
  score="$(sed -n "s/.*Overall exposure level for lanternfish.service: \([0-9.]*\).*/\1/p" /tmp/sec)"
  [[ -n "$score" ]] || { echo "no exposure score" >&2; exit 1; }
  echo "exposure $score (limit $MAX)"
  awk -v s="$score" -v m="$MAX" "BEGIN { exit !(s <= m) }"
' <"$ROOT/ops/release/lanternfish.service"

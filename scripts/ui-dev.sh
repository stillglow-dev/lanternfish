#!/usr/bin/env bash
# Start lanternfish-server with the web UI over the synthetic fixtures, for
# review. Everything lives in a
# private temp directory that is removed on exit; nothing is written under
# $LANTERNFISH_DATA or the repo.
#
#   scripts/ui-dev.sh            # serve on 127.0.0.1 until Ctrl-C
#   scripts/ui-dev.sh --smoke    # also run a scripted curl check (sign-in,
#                                # search, file, line range, permalink as
#                                # alice and as bob, sign-out), then stop
#   PORT=8790 scripts/ui-dev.sh  # a fixed port (default: a free one)
#
# Static-identity mode: two dev principals, alice@example.test (sees every
# fixture ref) and bob@example.test (no alpha-fork, no alpha feature-x).
# Their tokens are random per run and printed below; type one into the
# sign-in form. Open exactly the printed URL: the UI checks Host, so
# http://localhost:<port> is redirected to it (R159) when 127.0.0.1 was
# printed, and anything but a page GET there is refused.
set -euo pipefail
unset CDPATH # with it, cd can go elsewhere, and prints where it went
umask 077

SMOKE=0
case "${1:-}" in
  --smoke) SMOKE=1 ;;
  "") ;;
  *) echo "usage: $0 [--smoke]" >&2; exit 2 ;;
esac

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd -P)"
export PATH="/opt/homebrew/opt/rustup/bin:$HOME/.cargo/bin:/opt/homebrew/bin:$PATH"

TMP="$(mktemp -d "${TMPDIR:-/tmp}/lf-ui-dev.XXXXXX")"
SERVER_PID=""
cleanup() {
  if [[ -n "$SERVER_PID" ]]; then
    kill "$SERVER_PID" 2>/dev/null || true
    wait "$SERVER_PID" 2>/dev/null || true
  fi
  rm -rf "$TMP"
}
trap cleanup EXIT
trap 'exit 130' INT TERM

echo "building (offline)..." >&2
cargo build --offline --quiet --manifest-path "$ROOT/Cargo.toml" \
  -p lanternfish-server -p lanternfish-index
TARGET="$(cargo metadata --offline --format-version 1 --no-deps --manifest-path "$ROOT/Cargo.toml" |
  python3 -c 'import json,sys; print(json.load(sys.stdin)["target_directory"])')"
BIN="$TARGET/debug"

echo "building the fixtures in $TMP ..." >&2
"$ROOT/fixtures/make_fixtures.sh" "$TMP/fixtures" >/dev/null
"$BIN/lanternfish" index --manifest "$TMP/fixtures/fixtures.manifest.json" \
  --index-dir "$TMP/index" >/dev/null

token() { head -c 24 /dev/urandom | base64 | tr '+/' '-_' | tr -d '=\n'; }
ALICE="$(token)"
BOB="$(token)"
AH="$(printf '%s' "$ALICE" | "$BIN/lanternfish-server" token-hash)"
BH="$(printf '%s' "$BOB" | "$BIN/lanternfish-server" token-hash)"
cat >"$TMP/tokens.json" <<EOF
{"tokens":[
 {"blake3":"$AH","principal":{"id":"alice@example.test","display":"alice@example.test"}},
 {"blake3":"$BH","principal":{"id":"bob@example.test","display":"bob@example.test"}}]}
EOF
chmod 600 "$TMP/tokens.json"
cat >"$TMP/visibility.json" <<'EOF'
{"principals": {
  "alice@example.test": ["fixtures/*"],
  "bob@example.test": ["fixtures/*", "!fixtures/alpha-fork", "!fixtures/alpha@refs/heads/feature-x"]
}}
EOF

mkfifo "$TMP/out"
"$BIN/lanternfish-server" serve \
  --index "$TMP/index" \
  --tokens "$TMP/tokens.json" \
  --visibility "$TMP/visibility.json" \
  --listen "127.0.0.1:${PORT:-0}" \
  --ui >"$TMP/out" &
SERVER_PID=$!
URL=""
while IFS= read -r line; do
  case "$line" in
    "web UI at "*) URL="${line#web UI at }"; URL="${URL%/}"; break ;;
  esac
done <"$TMP/out"
# Keep draining the server's stdout so it never blocks on a full pipe.
cat "$TMP/out" >/dev/null &
if [[ -z "$URL" ]]; then
  echo "the server did not start" >&2
  exit 1
fi

cat <<EOF

lanternfish web UI (static-identity development mode)

  open:   $URL/
  alice:  $ALICE    (sees every fixture ref)
  bob:    $BOB    (no fixtures/alpha-fork, no alpha feature-x)

The tokens and the index live in $TMP and are removed on exit.
EOF

if [[ "$SMOKE" == 0 ]]; then
  echo "Ctrl-C to stop."
  wait "$SERVER_PID"
  exit $?
fi

# --smoke: sign in as alice, search, sign out, with curl only.
JAR="$TMP/cookies"
fail() { echo "smoke: FAIL: $*" >&2; exit 1; }
csrf_of() { sed -n 's/.*name="csrf" value="\([^"]*\)".*/\1/p' | sed -n 1p; }
status() { curl -s -o /dev/null -w '%{http_code} %{redirect_url}' "$@"; }

CSRF="$(curl -s -c "$JAR" "$URL/login?return_to=%2Fsearch%3Fq%3DHttpClient" | csrf_of)"
[[ -n "$CSRF" ]] || fail "no CSRF field on /login"
S="$(status -b "$JAR" -c "$JAR" -H "Origin: $URL" \
  --data-urlencode "csrf=$CSRF" --data-urlencode "token=$ALICE" "$URL/login")"
[[ "$S" == "303 $URL/search?q=HttpClient" ]] || fail "sign-in answered '$S'"
echo "smoke: sign-in   303 -> /search?q=HttpClient"
PAGE="$(curl -s -b "$JAR" "$URL/search?q=HttpClient&refs=refs%2F**")"
grep -q '<span class="principal" title="alice@example.test">alice@example.test</span>' <<<"$PAGE" || fail "not signed in"
grep -q '<li class="g"' <<<"$PAGE" || fail "no results"
grep -q 'Complete' <<<"$PAGE" || fail "no honesty panel"
echo "smoke: search    200, $(grep -o '<li class="g"' <<<"$PAGE" | wc -l | tr -d ' ') result groups, honesty panel shown"
# The file view: a file, a line range, and a commit-pinned permalink.
F="$URL/file?repo=fixtures%2Falpha-fork&path=src%2Fhttp_client.go"
PAGE="$(curl -s -b "$JAR" "$F")"
grep -q '<tr id="L1">' <<<"$PAGE" || fail "no file lines"
grep -q '<select id="ref" name="ref">' <<<"$PAGE" || fail "no ref switcher"
echo "smoke: file      200, $(grep -o '<tr id="L' <<<"$PAGE" | wc -l | tr -d ' ') lines, ref switcher shown"
N="$(curl -s -b "$JAR" "$F&lines=3-5" | grep -o '<tr id="L[0-9]*" class="sel">' | wc -l | tr -d ' ')"
[[ "$N" == 3 ]] || fail "lines=3-5 marked $N rows"
echo "smoke: lines     3-5 marked"
# The permalink's href, with &amp; decoded.
PERMA="$(sed -n 's/.*<a id="permalink" href="\([^"]*\)".*/\1/p' <<<"$PAGE" | sed 's/&amp;/\&/g')"
[[ "$PERMA" == /file\?*"&at="* ]] || fail "no permalink ('$PERMA')"
PAGE="$(curl -s -b "$JAR" "$URL$PERMA")"
grep -q 'Pinned at commit' <<<"$PAGE" || fail "permalink not pinned"
echo "smoke: pinned    $PERMA"
# bob cannot see alpha-fork: the same link is the page for a repo that
# does not exist (404, same bytes once the repo name and CSRF are masked).
BJAR="$TMP/bob-cookies"
CSRF="$(curl -s -c "$BJAR" "$URL/login" | csrf_of)"
S="$(status -b "$BJAR" -c "$BJAR" -H "Origin: $URL" \
  --data-urlencode "csrf=$CSRF" --data-urlencode "token=$BOB" "$URL/login")"
[[ "$S" == "303 $URL/" ]] || fail "bob sign-in answered '$S'"
mask() { sed -e 's/name="csrf" value="[^"]*"/name="csrf" value="X"/g' -e "s/$1/REPO/g"; }
CODE_B="$(curl -s -o "$TMP/bob.html" -w '%{http_code}' -b "$BJAR" "$URL$PERMA")"
NOPE="${PERMA//alpha-fork/alpha-nope}"
CODE_N="$(curl -s -o "$TMP/nope.html" -w '%{http_code}' -b "$BJAR" "$URL$NOPE")"
[[ "$CODE_B" == 404 && "$CODE_N" == 404 ]] || fail "bob: $CODE_B / $CODE_N"
grep -q '<h2>Repository not found</h2>' "$TMP/bob.html" || fail "bob: not the not-found page"
if ! diff <(mask alpha-fork <"$TMP/bob.html") <(mask alpha-nope <"$TMP/nope.html") >/dev/null; then
  fail "bob's page for the hidden repo differs from the nonexistent one"
fi
echo "smoke: as bob    404 not found, identical to a repo that does not exist"
# The finder and query help (v4): alice finds the fork's file, bob does
# not, and bob's page scoped to the hidden repo is the nonexistent one's.
FIND="$URL/find?q=http_client"
curl -s -b "$JAR" "$FIND" | grep 'alpha-fork' >/dev/null || fail "find: alice does not see alpha-fork"
PAGE_B="$(curl -s -b "$BJAR" "$FIND")"
grep -q 'src/http_client.go' <<<"$PAGE_B" || fail "find: bob sees no file"
if grep -q 'alpha-fork' <<<"$PAGE_B"; then fail "find: bob sees alpha-fork"; fi
curl -s -b "$BJAR" "$FIND&repo=fixtures%2Falpha-fork" >"$TMP/bob.html"
curl -s -b "$BJAR" "$FIND&repo=fixtures%2Falpha-nope" >"$TMP/nope.html"
if ! diff <(mask alpha-fork <"$TMP/bob.html") <(mask alpha-nope <"$TMP/nope.html") >/dev/null; then
  fail "find: bob's page for the hidden repo differs from the nonexistent one"
fi
echo "smoke: find      alice sees alpha-fork, bob does not; hidden equals nonexistent"
EX="$URL/explain?q=HttpClient&refs=refs%2F**"
curl -s -b "$JAR" "$EX" | grep 'alpha-fork@' >/dev/null || fail "explain: alice's scope lacks alpha-fork"
PAGE_B="$(curl -s -b "$BJAR" "$EX")"
grep -q 'fixtures/alpha@' <<<"$PAGE_B" || fail "explain: bob has no scope"
if grep -q 'alpha-fork' <<<"$PAGE_B"; then fail "explain: bob sees alpha-fork"; fi
echo "smoke: explain   scope lists alpha-fork for alice only"
CSRF="$(csrf_of <<<"$PAGE")"
S="$(status -b "$JAR" -c "$JAR" -H "Origin: $URL" --data-urlencode "csrf=$CSRF" "$URL/logout")"
[[ "$S" == "303 $URL/login?signed_out=1" ]] || fail "sign-out answered '$S'"
echo "smoke: sign-out  303 -> /login?signed_out=1"
S="$(status -b "$JAR" "$URL/search?q=HttpClient")"
[[ "$S" == "303 $URL/login?return_to=%2Fsearch%3Fq%3DHttpClient" ]] || fail "after sign-out: '$S'"
echo "smoke: signed out: /search answers 303 -> /login"
echo "smoke: OK"

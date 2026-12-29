#!/usr/bin/env bash
# Tests of scripts/check-agent-plugin.sh with a stand-in `claude` and a
# stand-in `lfrg`: every way it fails, the code for a machine without `claude`,
# and that the user's own configuration and environment never reach `claude`.
# The last checks read the real tree: the pinned version, and the job
# agent-plugin of .github/workflows/ci.yml. The real `claude` is not run here.
set -uo pipefail
export LC_ALL=C
unset BASH_ENV ENV CDPATH CLAUDE_CONFIG_DIR

ROOT="$(cd "$(dirname "$0")/.." && pwd -P)"
SCRIPT="$ROOT/scripts/check-agent-plugin.sh"
PINS="$ROOT/scripts/agent-plugin"
TMP="$(mktemp -d)" || exit 1
[ -d "$TMP" ] || exit 1
TMP="$(cd "$TMP" && pwd -P)"
trap 'rm -rf "$TMP"' EXIT
FAILS=0

report() { # name, 1 if good, text
  if [ "$2" = 1 ]; then
    echo "ok   $1"
  else
    echo "FAIL $1:"
    printf '%s\n' "$3" | sed 's/^/    /'
    FAILS=$((FAILS + 1))
  fi
}
check() { # name, wanted exit, pattern the output must hold
  local good=0
  if [ "$rc" = "$2" ] && grep -e "$3" <<<"$out" >/dev/null; then good=1; fi
  report "$1" "$good" "exit $rc (wanted $2), wanted '$3' in: $out"
}
same() { # name, wanted, got
  local good=0
  [ "$2" != "$3" ] || good=1
  report "$1" "$good" "wanted '$2', got '$3'"
}

# ---- the stand-ins
# For the run without `claude`, PATH holds these programs and nothing else, so
# that a real one of this machine is not found. Elsewhere the stand-in is first.
mkdir -p "$TMP/tools" "$TMP/claude" "$TMP/home/.claude" "$TMP/own-config" "$TMP/t"
for t in bash basename dirname env python3; do
  p="$(type -P "$t")" || { echo "FAIL $t is missing"; exit 1; }
  ln -s "$p" "$TMP/tools/$t"
done
# The script gives it an empty environment, so its files are written in here.
cat >"$TMP/claude/claude" <<STUB
#!/bin/bash
echo "\$*" >>"$TMP/calls"
{ echo "== \$*"; env; } >>"$TMP/envs"
scenario="\$(cat "$TMP/scenario")"
STUB
cat >>"$TMP/claude/claude" <<'STUB'
valid='"strict":false,"success":true,"manifest":{"errors":[],"warnings":[]},"contents":[]'
warned() { # more warnings, errors, contents
  echo '{"strict":true,"success":false,"manifest":{"errors":['"$2"'],"warnings":[{"path":"version","message":"No version specified. Consider adding one"}'"$1"']},"contents":['"$3"']}'
  exit 1
}
found='"enabled":true'
case "$*" in
  --version) echo "9.9.9 (Claude Code)" ;;
  "plugin validate . --json")
    [ "$scenario" != bad-marketplace ] || { echo '{"success":false}'; exit 1; }
    echo "{$valid}" ;;
  "plugin validate ./docs/agents --strict --json")
    case "$scenario" in
      version-given) echo "{$valid}" ;;
      other-warning) warned ',{"path":"licence","message":"Unknown field"}' '' '' ;;
      only-other-warning) echo '{"strict":true,"success":false,"manifest":{"errors":[],"warnings":[{"path":"licence","message":"Unknown field"}]},"contents":[]}'; exit 1 ;;
      plugin-error) warned '' '{"path":"mcpServers","message":"Invalid input"}' '' ;;
      skill-warning) warned '' '' '{"file":"SKILL.md","errors":[],"warnings":[{"message":"x"}]}' ;;
      not-json) echo "Validation failed"; exit 1 ;;
      validator-broke) echo "Unexpected error during validation: x" >&2; exit 2 ;;
      *) warned '' '' '' ;;
    esac ;;
  "plugin marketplace add ./") [ "$scenario" != no-add ] || exit 1; echo "from $PWD" ;;
  "plugin install lanternfish@lanternfish") [ "$scenario" != no-install ] || exit 1 ;;
  "plugin list --json")
    case "$scenario" in
      not-listed) echo '[{"id":"other@builtin","enabled":true}]'; exit 0 ;;
      disabled) found='"enabled":false' ;;
      load-error) found='"enabled":true,"errors":["Path not found"]' ;;
      list-fails) exit 1 ;;
    esac
    echo '[{"id":"other@builtin","enabled":false},{"id":"lanternfish@lanternfish",'"$found"'}]' ;;
  "mcp list")
    echo "Checking MCP server health…"
    echo
    state="✔ Connected"
    case "$scenario" in
      other-server) echo "extra: sh - ✔ Connected" ;;
      untrusted) state='- Not checked (folder not trusted; run `claude` here)' ;;
      not-connected) state="✘ Failed to connect — CONNECTION_CLOSED: Connection closed" ;;
      no-server) exit 0 ;;
      list-exits) exit 3 ;;
    esac
    python3 -I -c 'import json, os, sys
c = json.load(open(os.environ["CLAUDE_CONFIG_DIR"] + "/.claude.json"))
sys.exit(c["projects"] != {os.getcwd(): {"hasTrustDialogAccepted": True}} or os.listdir(".") != [])' || state="✘ the folder is not an empty trusted one"
    [ "$scenario" = never-started ] || lfrg mcp || state="✘ Failed to connect"
    echo "plugin:lanternfish:lanternfish: lfrg mcp - $state" ;;
  *) echo "claude: unexpected: $*" >&2; exit 64 ;;
esac
STUB
cat >"$TMP/lfrg" <<'STUB'
#!/usr/bin/env python3
import json, os, re, sys, urllib.request
if sys.argv[1:] != ["mcp"]:
    sys.exit("lfrg: unexpected")
conf = open(os.environ["XDG_CONFIG_HOME"] + "/lanternfish/client.toml").read()
conf = dict(re.findall(r'(?m)^(\w+) = "(.*)"$', conf))
ask = {"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"protocolVersion": "2025-06-18"}}
answer = urllib.request.urlopen(urllib.request.Request(
    conf["server"] + "/mcp", json.dumps(ask).encode(),
    {"Authorization": "Bearer " + open(conf["token_file"]).read().strip()}))
sys.exit("result" not in json.load(answer))
STUB
chmod 755 "$TMP/claude/claude" "$TMP/lfrg"
echo mine >"$TMP/home/.claude/settings.json"
echo mine >"$TMP/own-config/settings.json"

run() { # scenario, arguments of the script: sets out and rc
  echo "$1" >"$TMP/scenario"
  shift
  : >"$TMP/calls"
  : >"$TMP/envs"
  out="$(env -i PATH="$WITH" HOME="$TMP/home" TMPDIR="${T:-$TMP/t}" ${OWN:+CLAUDE_CONFIG_DIR="$OWN"} \
    ANTHROPIC_API_KEY=not-a-key LANTERNFISH_SERVER=http://127.0.0.1:1 bash "$SCRIPT" "$@" 2>&1)"
  rc=$?
}
WITH="$TMP/claude:$PATH"
FULL="--version|plugin validate . --json|plugin validate ./docs/agents --strict --json|plugin marketplace add ./|plugin install lanternfish@lanternfish|plugin list --json|mcp list|"
called() { tr '\n' '|' <"$TMP/calls"; }

# ---- it passes
run good --lfrg "$TMP/lfrg"
check "everything passes" 0 "^ok   the plugin's server connects"
same "... with these commands and no other" "$FULL" "$(called)"
check "... and says each" 0 "^+ claude plugin list --json$"
check "... the marketplace is the working tree" 0 "^from $ROOT$"
run good
check "without --lfrg it says what it did not look at" 0 "^NOT CHECKED: that the plugin's server connects"
same "... and does not ask" "${FULL%mcp list|}" "$(called)"
run version-given
check "a report without a warning passes" 0 "^ok   the plugin is valid"

# ---- no claude
WITH="$TMP/tools"
run good --lfrg "$TMP/lfrg"
check "without claude it has a code of its own" 77 "^SKIPPED: no claude$"
WITH="$TMP/claude:$PATH"

# ---- the validator
run bad-marketplace
check "a marketplace that is refused fails" 1 "FAIL: the validator refuses .claude-plugin/marketplace.json"
same "... and nothing is installed" "--version|plugin validate . --json|" "$(called)"
for s in plugin-error other-warning only-other-warning skill-warning not-json validator-broke; do
  run "$s"
  check "docs/agents, $s: fails" 1 "FAIL: the validator refuses docs/agents"
done

# ---- the install
run no-add
check "a marketplace that cannot be added fails" 1 "FAIL: the marketplace cannot be added"
run no-install
check "a plugin that cannot be installed fails" 1 "FAIL: the plugin cannot be installed"
run list-fails
check "a list that fails" 1 "FAIL: claude plugin list"
run not-listed
check "a plugin that is not listed fails" 1 "lanternfish@lanternfish is listed 0 times"
run disabled
check "a plugin that is not enabled fails" 1 "lanternfish@lanternfish is not enabled"
run load-error
check "a plugin with a load error fails" 1 "load errors: .*Path not found"

# ---- the connection
for s in untrusted not-connected; do
  run "$s" --lfrg "$TMP/lfrg"
  check "the server, $s: fails" 1 "FAIL: the plugin's server is not connected"
done
for s in other-server no-server; do
  run "$s" --lfrg "$TMP/lfrg"
  check "the server, $s: fails" 1 "FAIL: claude mcp list has another server"
done
run list-exits --lfrg "$TMP/lfrg"
check "claude mcp list that fails" 1 "FAIL: claude mcp list (exit 3)"
run never-started --lfrg "$TMP/lfrg"
check "a connection that lfrg did not make fails" 1 "lfrg did not reach the stand-in server"

# ---- the user's own configuration
for OWN in "" "$TMP/own-config"; do
  run good --lfrg "$TMP/lfrg"
  check "with ${OWN:-no} CLAUDE_CONFIG_DIR of the user's it passes" 0 "^ok   the plugin's server connects"
  same "... each command has a throwaway one" "7 7" \
    "$(grep -c "^CLAUDE_CONFIG_DIR=$TMP/t/[^/]*/config$" "$TMP/envs") $(grep -c "^HOME=$TMP/t/[^/]*/home$" "$TMP/envs")"
  same "... no variable of the user's" "" "$(grep -e ANTHROPIC -e LANTERNFISH -e own-config "$TMP/envs")"
  same "... updates off, and no way out" "7 7" \
    "$(grep -c '^DISABLE_UPDATES=1$' "$TMP/envs") $(grep -c '^HTTPS_PROXY=http://127.0.0.1:9$' "$TMP/envs")"
done
OWN=""
same "the user's files are as they were" "mine mine settings.json settings.json" \
  "$(cat "$TMP/home/.claude/settings.json" "$TMP/own-config/settings.json" | tr '\n' ' ')$(ls -A "$TMP/home/.claude") $(ls -A "$TMP/own-config")"
same "no temporary directory is left" "" "$(ls -A "$TMP/t")"
T="$TMP/none" run good
check "without a temporary directory it refuses" 2 "nothing was run"
same "... before claude is called" "" "$(called)"
mkdir "$TMP/own-config/t"
OWN="$TMP/own-config" T="$TMP/own-config/t" run good
check "a temporary directory in the user's configuration is refused" 2 "is in your configuration directory .*; nothing was run"
same "... before claude is called, there too" "" "$(called)"

# ---- usage
run good --lfrg "$TMP/none"
check "an lfrg that does not exist is refused" 2 "no program at"
run good --lfrg
check "--lfrg alone is refused" 2 "usage:"
run good --all
check "an unknown option is refused" 2 "usage:"

# ---- the real tree
same "one exact version is pinned, and each package has its digest" "ok" "$(python3 -I - "$PINS" <<'PY'
import json, re, sys
want = json.load(open(sys.argv[1] + "/package.json"))["dependencies"]
lock = json.load(open(sys.argv[1] + "/package-lock.json"))["packages"]
version = want.get("@anthropic-ai/claude-code", "")
packages = {k: v for k, v in lock.items() if k}
# The package with the program is named too: npm does not enforce the digest of
# one that is only optional.
program = "@anthropic-ai/claude-code-linux-x64"
good = (want == {"@anthropic-ai/claude-code": version, program: version} and re.fullmatch(r"\d+\.\d+\.\d+", version)
        and lock[""]["dependencies"] == want and not packages["node_modules/" + program].get("optional")
        and all(k.startswith("node_modules/@anthropic-ai/claude-code") and v["version"] == version
                and v["integrity"].startswith("sha512-") and v["resolved"].startswith("https://registry.npmjs.org/@anthropic-ai/")
                for k, v in packages.items()))
print("ok" if good else "no: %s" % version)
PY
)"
same "maintainers.md names it" 1 \
  "$(grep -c "Claude Code $(sed -n 's/^    "@anthropic-ai\/claude-code": "\([0-9.]*\)",$/\1/p' "$PINS/package.json") " "$ROOT/docs/maintainers.md")"
CI="$ROOT/.github/workflows/ci.yml"
rc=0
out="$(awk '/^  [A-Za-z0-9_-]+:$/ { in_job = ($0 == "  agent-plugin:") } /^[^ #]/ { in_job = 0 } in_job' "$CI")"
check "ci.yml runs it weekly or by hand" 0 \
  "^    if: \${{ (github.event_name == 'schedule' && github.event.schedule == '17 6 \* \* 0') || inputs.agent_plugin }}\$"
# shellcheck disable=SC2016
check "... with the pinned version" 0 '^          npm ci --prefix "\$RUNNER_TEMP/claude" '
check "... and the client it built" 0 'scripts/check-agent-plugin.sh --lfrg target/debug/lfrg || rc=\$?$'
# shellcheck disable=SC2016
check "... and a missing claude is a failure there" 0 '^          if \[ "\$rc" = 77 \]; then echo .*; exit 1; fi$'

if [ "$FAILS" -ne 0 ]; then
  echo "$FAILS check(s) failed"
  exit 1
fi
echo "all checks passed"

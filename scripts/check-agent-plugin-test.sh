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
kind=plugin field=version
valid() { echo '{"strict":true,"success":true,"manifest":{"type":"'"$kind"'","errors":[],"warnings":[]},"contents":[]}'; }
warned() { # more warnings, errors, contents
  echo '{"strict":true,"success":false,"manifest":{"type":"'"$kind"'","errors":['"$2"'],"warnings":[{"path":"'"$field"'","message":"No version specified. Consider adding one"}'"$1"']},"contents":['"$3"']}'
  exit "${warned_rc:-1}"
}
found='"enabled":true'
case "$scenario $*" in
  "hangs-first --version" | "hangs plugin validate . "*) exec sleep 60 ;;
  "slow --version") sleep 6 ;;
esac
case "$*" in
  --version) echo "9.9.9 (Claude Code)" ;;
  "plugin validate . --strict --json")
    kind=marketplace field='plugins[0] plugin.json → version'
    case "$scenario" in
      version-given) valid ;;
      market-refused) echo '{"success":false}'; exit 1 ;;
      market-error) warned '' '{"path":"plugins","message":"Invalid input"}' '' ;;
      market-misspelt) warned ',{"path":"descripton","message":"Unknown field"}' '' '' ;;
      market-lenient) warned_rc=0 warned ',{"path":"descripton","message":"Unknown field"}' '' '' ;;
      *) warned '' '' '' ;;
    esac ;;
  "plugin validate ./docs/agents --strict --json")
    case "$scenario" in
      version-given) valid ;;
      other-warning) warned ',{"path":"licence","message":"Unknown field"}' '' '' ;;
      only-other-warning) echo '{"strict":true,"success":false,"manifest":{"type":"plugin","errors":[],"warnings":[{"path":"licence","message":"Unknown field"}]},"contents":[]}'; exit 1 ;;
      plugin-error) warned '' '{"path":"mcpServers","message":"Invalid input"}' '' ;;
      skill-warning) warned '' '' '{"file":"SKILL.md","errors":[],"warnings":[{"message":"x"}]}' ;;
      not-json) echo "Validation failed"; exit 1 ;;
      validator-broke) echo "Unexpected error during validation: x" >&2; exit 2 ;;
      *) warned '' '' '' ;;
    esac ;;
  "plugin marketplace add ./") [ "$scenario" != no-add ] || exit 1; echo "from $PWD" ;;
  "plugin marketplace add stillglow-dev/lanternfish --sparse .claude-plugin docs/agents")
    [ "$scenario" != no-sparse ] || exit 1
    # As the real one: it tries ssh, and then clones over https.
    ! ssh -T git@github.com || exit 1
    to="$CLAUDE_CONFIG_DIR/checkout"
    git clone -q --no-local --depth 1 --no-checkout -- https://github.com/stillglow-dev/lanternfish.git "$to" || exit 1
    [ "$scenario" = sparse-ignored ] || git -C "$to" sparse-checkout set --cone -- "${@:6}" || exit 1
    git -C "$to" read-tree -u --reset HEAD ;;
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
# These say what is made, and where: a directory that is made and removed again
# leaves nothing else to see.
mkdir "$TMP/spy"
for t in mktemp mkdir; do
  p="$(type -P "$t")" || { echo "FAIL $t is missing"; exit 1; }
  printf '#!/bin/bash\necho "%s $*" >>"%s"\nexec "%s" "$@"\n' "$t" "$TMP/made" "$p" >"$TMP/spy/$t"
done
# A git that cannot write a configuration file, and is git for the rest.
mkdir "$TMP/no-config"
p="$(type -P git)" || { echo "FAIL git is missing"; exit 1; }
# shellcheck disable=SC2016
printf '#!/bin/bash\n[ "$1" != config ] || exit 4\nexec "%s" "$@"\n' "$p" >"$TMP/no-config/git"
# WSL's own wslpath, for a machine whose drive C: is where the file says.
mkdir "$TMP/wsl"
cat >"$TMP/wsl/wslpath" <<STUB
#!/bin/bash
[ "\$*" = '-u C:\\' ] && cat "$TMP/drive-c"
STUB
# A timeout that ends nothing and says what it was asked for.
mkdir "$TMP/no-end"
cat >"$TMP/no-end/timeout" <<STUB
#!/bin/bash
echo "\$1 \$2 \$3" >>"$TMP/limits"
exec "\${@:4}"
STUB
# A python3 that is python3, but for the stand-in server, where the file `server`
# says what happens.
mkdir "$TMP/python"
p="$(type -P python3)"
cat >"$TMP/python/python3" <<STUB
#!/bin/bash
real="$p"
how="\$(cat "$TMP/server")"
STUB
cat >>"$TMP/python/python3" <<'STUB'
case "${2:-}" in */fixture_server.py) ;; *) exec "$real" "$@" ;; esac
case "$how" in
  slow) sleep 12 ;;
  ends)
    for i in $(seq 30); do echo "line $i." >&2; done
    printf '\033[31mno socket\033[0m\r\n' >&2
    exit 3 ;;
  silent) echo "still thinking" >&2; exec sleep 600 ;;
  no-number) echo "80 or so" >"$3"; exec sleep 600 ;;
  too-high) echo 65536 >"$3"; exec sleep 600 ;;
  no-lookup) # a name lookup, which can take long, is an error here
    exec "$real" -I -c 'import runpy, socket, sys
def lookup(*a): sys.exit("a name was looked up")
socket.getfqdn = socket.gethostbyaddr = lookup
sys.argv = sys.argv[1:]
runpy.run_path(sys.argv[0], run_name="__main__")' "${@:2}" ;;
esac
exec "$real" "$@"
STUB
chmod 755 "$TMP/python/python3" "$TMP/claude/claude" "$TMP/lfrg" "$TMP/spy/mktemp" "$TMP/spy/mkdir" "$TMP/no-config/git" "$TMP/wsl/wslpath" "$TMP/no-end/timeout"
echo mine >"$TMP/home/.claude/settings.json"
echo mine >"$TMP/own-config/settings.json"

run() { # scenario, arguments of the script: sets out and rc
  echo "$1" >"$TMP/scenario"
  shift
  : >"$TMP/calls"
  : >"$TMP/envs"
  : >"$TMP/made"
  out="$(env -i PATH="$WITH" HOME="$TMP/home" TMPDIR="${T:-$TMP/t}" ${OWN:+CLAUDE_CONFIG_DIR="$OWN"} \
    AGENT_PLUGIN_CHECK_ROOT="$MACHINE" ${START_LIMIT:+AGENT_PLUGIN_CHECK_START_LIMIT="$START_LIMIT"} \
    ${BUDGET:+AGENT_PLUGIN_CHECK_BUDGET="$BUDGET"} ANTHROPIC_API_KEY=not-a-key LANTERNFISH_SERVER=http://127.0.0.1:1 bash "$SCRIPT" "$@" 2>&1)"
  rc=$?
}
WITH="$TMP/spy:$TMP/claude:$PATH"
MACHINE="$TMP/machine" # stands for /, so that a managed machine passes this test too
mkdir "$MACHINE"
FULL="--version|plugin validate . --strict --json|plugin validate ./docs/agents --strict --json|plugin marketplace add ./|plugin install lanternfish@lanternfish|plugin list --json|plugin marketplace add stillglow-dev/lanternfish --sparse .claude-plugin docs/agents|plugin install lanternfish@lanternfish|plugin list --json|mcp list|"
called() { tr '\n' '|' <"$TMP/calls"; }

# ---- it passes
run good --lfrg "$TMP/lfrg"
check "everything passes" 0 "^ok   the plugin's server connects"
same "... with these commands and no other" "$FULL" "$(called)"
check "... and says each" 0 "^+ claude plugin list --json$"
check "... the marketplace is the working tree" 0 "^from $ROOT$"
check "... the README's --sparse line works" 0 "^ok   the plugin installs with the README's --sparse line$"
check "... it prints the allowed warning of the marketplace" 0 "^     warning (allowed): plugins\[0\] plugin.json → version: No version"
check "... and of the plugin" 0 "^     warning (allowed): version: No version"
run good
check "without --lfrg it says what it did not look at" 0 "^NOT CHECKED: that the plugin's server connects"
same "... and does not ask" "${FULL%mcp list|}" "$(called)"
run version-given
check "a report without a warning passes" 0 "^ok   docs/agents is valid"
same "... and prints none" "" "$(grep warning <<<"$out")"

# ---- no claude
WITH="$TMP/tools"
run good --lfrg "$TMP/lfrg"
check "without claude it has a code of its own" 77 "^SKIPPED: no claude$"
WITH="$TMP/spy:$TMP/claude:$PATH"

# ---- the validator
for s in market-refused market-error market-misspelt market-lenient; do
  run "$s"
  check "the marketplace, $s: fails" 1 "FAIL: the validator refuses .claude-plugin/marketplace.json"
  same "... and nothing is installed" "--version|plugin validate . --strict --json|" "$(called)"
done
check "... and the warning is printed" 1 "^     warning: descripton: Unknown field$"
for s in plugin-error other-warning only-other-warning skill-warning not-json validator-broke; do
  run "$s"
  check "docs/agents, $s: fails" 1 "FAIL: the validator refuses docs/agents"
done

# ---- the install
run no-add
check "a marketplace that cannot be added fails" 1 "FAIL: the marketplace cannot be added"
run no-sparse
check "a --sparse line that does not work fails" 1 "FAIL: the marketplace cannot be added with --sparse"
run sparse-ignored
check "a --sparse that fetches everything fails" 1 "FAIL: --sparse fetched other directories too"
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
WITH="$TMP/no-config:$WITH" run good
check "a git that cannot write the throwaway configuration is said" 2 "check-agent-plugin: no copy of the working tree as a repository$"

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

# ---- the start of the stand-in server
server() { # how it starts, seconds to wait for it (none: as always)
  echo "$1" >"$TMP/server"
  WITH="$TMP/python:$WITH" START_LIMIT="${2:-}" run good --lfrg "$TMP/lfrg"
}
server slow
check "a server that needs 12 s to start is waited for (this one case takes 12 s)" 0 "^ok   the plugin's server connects"
server no-lookup
check "the server starts without a name lookup" 0 "^ok   the plugin's server connects"
server ends
check "a server that ends is said, with its status" 2 "^check-agent-plugin: the stand-in server ended before it wrote its port (exit 3)"
check "... and its last line, without control characters" 2 '^    \[31mno socket\[0m$'
same "... and 20 lines of it, no more" "19 line 12." "$(grep -c '^    line ' <<<"$out") $(sed -n 's/^    \(line .*\)/\1/p' <<<"$out" | sed -n 1p)"
server silent 2
check "a server that writes no port is said" 2 "^check-agent-plugin: the stand-in server did not write its port within 2 s"
check "... with what it wrote" 2 "^    still thinking$"
server no-number
check "a port that is no number is refused" 2 "^check-agent-plugin: the stand-in server's port is not a number from 1 to 65535: 80 or so$"
server too-high
check "... and one that is too high" 2 "^check-agent-plugin: the stand-in server's port is not a number from 1 to 65535: 65536$"

# ---- the time for the whole check
# (Whole seconds of the clock: a limit of 1 can be over at once.)
: >"$TMP/limits"
WITH="$TMP/no-end:$WITH" run good --lfrg "$TMP/lfrg"
check "with time enough it passes" 0 "^ok   the plugin's server connects"
same "... and each command may take 300 s" "10 -k 10 300" "$(sort "$TMP/limits" | uniq -c | sed 's/^ *//')"
: >"$TMP/limits"
WITH="$TMP/no-end:$WITH" BUDGET=90 run good
same "... or what is left, if that is less" "" "$(awk '$3 > last && NR > 1 || $3 > 90 { print } { last = $3 }' "$TMP/limits")"
same "... in each of them" 9 "$(grep -c . "$TMP/limits")"
WITH="$TMP/no-end:$WITH" BUDGET=5 run slow
check "a command does not start when the time is spent" 2 "^check-agent-plugin: the 5 s for the whole check are spent, in: claude plugin validate \. --strict --json$"
same "... and is not called" "--version|" "$(called)"
if type -P timeout >/dev/null; then
  BUDGET=5 run hangs-first
  check "a command that hangs is ended when the time is spent, and named" 2 "^check-agent-plugin: the 5 s for the whole check are spent, in: claude --version$"
  same "... and is no failed check" "" "$(grep FAIL <<<"$out")"
  BUDGET=8 run hangs
  check "... and a later one too" 2 "^check-agent-plugin: the 8 s for the whole check are spent, in: claude plugin validate \. --strict --json$"
  same "... after which nothing is called" "--version|plugin validate . --strict --json|" "$(called)"
else
  echo "NOT CHECKED: that a command that hangs is ended (no timeout program here)"
fi
echo silent >"$TMP/server"
# On a slow machine the time can be spent before the server is started. That run
# says so by naming a command of claude, and the next one gets 60 s more: less
# than the 99 s that the server is waited for, so the time is what ends the wait.
for BUDGET in 20 80 140 200 260 320 380 440 500 560; do
  WITH="$TMP/no-end:$TMP/python:$WITH" START_LIMIT=99 run good --lfrg "$TMP/lfrg"
  grep "are spent, in: claude " <<<"$out" >/dev/null || break
done
check "the start of the stand-in server counts too" 2 "^check-agent-plugin: the $BUDGET s for the whole check are spent, in: the start of the stand-in server$"
for BUDGET in 0 1000 x; do
  run good
  check "a time of $BUDGET is refused" 2 "AGENT_PLUGIN_CHECK_BUDGET is not a number from 1 to 999$"
done
BUDGET=""

# ---- a managed machine
managed() { # name, the path that says so
  run good --lfrg "$TMP/lfrg"
  check "managed, $1: a code of its own" 78 "^NOT CHECKED: managed: $2 "
  check "... after the rest passed" 78 "^ok   the plugin installs with the README's --sparse line$"
  same "... and no server is started" "${FULL%mcp list|}" "$(called)"
}
for f in etc/claude-code/managed-mcp.json etc/claude-code/managed-settings.d/10-x.json \
  "Library/Application Support/ClaudeCode/managed-settings.json" "mnt/c/Program Files/ClaudeCode/managed-mcp.json"; do
  mkdir -p "$MACHINE/$(dirname "$f")"
  echo '{}' >"$MACHINE/$f"
  managed "$f" "$MACHINE/${f%%/managed-*}"
  rm -r "${MACHINE:?}/${f%%/*}"
done
for f in com.anthropic.claudecode.plist somebody/com.anthropic.claudecode.plist; do
  f="Library/Managed Preferences/$f"
  mkdir -p "$MACHINE/$(dirname "$f")"
  : >"$MACHINE/$f"
  managed "$f" "$MACHINE/$f"
  rm -r "$MACHINE/Library"
done
# WSL: the drive C: is where the mount table or wslpath says, and only there is a
# Windows program run.
windows() { # where C: is: puts a reg.exe there that knows the key
  mkdir -p "$MACHINE$1/Windows/System32"
  # shellcheck disable=SC2016
  printf '#!/bin/sh\n: >"%s"\n[ "$1 $2" = "query HKLM\\SOFTWARE\\Policies\\ClaudeCode" ]\n' "$TMP/reg-ran" >"$MACHINE$1/Windows/System32/reg.exe"
  chmod 755 "$MACHINE$1/Windows/System32/reg.exe"
}
mounts() { mkdir -p "$MACHINE/proc" && printf '%s\n' 'none / ext4 rw 0 0' "$@" >"$MACHINE/proc/mounts"; }
windows /mnt/c
mounts 'C:\134 /mnt/c 9p rw,aname=drvfs;path=C:\;uid=1000 0 0'
managed "the registry, from WSL 2" 'HKLM.*ClaudeCode'
mounts 'C: /mnt/c drvfs rw,noatime 0 0'
managed "the registry, from WSL 1" 'HKLM.*ClaudeCode'
rm "$TMP/reg-ran"
mounts 'D:\134 /mnt/c 9p rw,aname=drvfs;path=D:\ 0 0' 'c: /mnt/c fuse.sshfs rw 0 0' 'C:\134Users /mnt/c 9p rw,aname=drvfs 0 0'
run good --lfrg "$TMP/lfrg"
check "a reg.exe that is not on a mounted C: does not count" 0 "^ok   the plugin's server connects"
same "... and is not run" "" "$(ls "$TMP/reg-ran" 2>/dev/null)"
rm -r "${MACHINE:?}/mnt"
windows "/win dir/c"
mounts 'C:\134 /win\040dir/c 9p rw,aname=drvfs;path=C:\ 0 0'
managed "the registry, C: mounted elsewhere" 'HKLM.*ClaudeCode'
rm -r "$MACHINE/win dir/c/Windows"
mkdir -p "$MACHINE/win dir/c/Program Files/ClaudeCode"
echo '{}' >"$MACHINE/win dir/c/Program Files/ClaudeCode/managed-settings.json"
managed "a file, C: mounted elsewhere" "$MACHINE/win dir/c/Program Files/ClaudeCode"
mounts
echo "/win dir/c/" >"$TMP/drive-c"
WITH="$TMP/wsl:$WITH" managed "a file, C: where wslpath says" "$MACHINE/win dir/c/Program Files/ClaudeCode"
rm -r "$MACHINE/win dir/c/Program Files"
windows "/win dir/c"
WITH="$TMP/wsl:$WITH" managed "the registry, C: where wslpath says" 'HKLM.*ClaudeCode'
# The same reg.exe with nothing that says where C: is, and then with a mount
# that does, next to a wslpath that agrees and to one that knows no C:.
rm "$TMP/reg-ran"
run good --lfrg "$TMP/lfrg"
check "a reg.exe on a drive that only an absent wslpath knows does not count" 0 "^ok   the plugin's server connects"
same "... and is not run" "" "$(ls "$TMP/reg-ran" 2>/dev/null)"
mounts 'C:\134 /win\040dir/c 9p rw,aname=drvfs;path=C:\ 0 0'
managed "the registry, C: mounted, without wslpath" 'HKLM.*ClaudeCode'
WITH="$TMP/wsl:$WITH" managed "the registry, C: mounted, and wslpath says the same" 'HKLM.*ClaudeCode'
rm "$TMP/drive-c" # wslpath fails
WITH="$TMP/wsl:$WITH" managed "the registry, C: mounted, and wslpath knows no C:" 'HKLM.*ClaudeCode'
rm -r "$MACHINE/win dir" "$MACHINE/proc"
mkdir -p "$MACHINE/etc/claude-code/managed-settings.d"
run good
check "managed, without --lfrg nothing changes" 0 "^NOT CHECKED: that the plugin's server connects"
rm -r "$MACHINE/etc/claude-code/managed-settings.d"
run good --lfrg "$TMP/lfrg"
check "an empty system directory is no managed configuration" 0 "^ok   the plugin's server connects"

# ---- the user's own configuration
for OWN in "" "$TMP/own-config"; do
  run good --lfrg "$TMP/lfrg"
  check "with ${OWN:-no} CLAUDE_CONFIG_DIR of the user's it passes" 0 "^ok   the plugin's server connects"
  same "... each command has a throwaway one" "7 3 10" \
    "$(grep -c "^CLAUDE_CONFIG_DIR=$TMP/t/[^/]*/config$" "$TMP/envs") $(grep -c "^CLAUDE_CONFIG_DIR=$TMP/t/[^/]*/config-sparse$" "$TMP/envs") $(grep -c "^HOME=$TMP/t/[^/]*/home$" "$TMP/envs")"
  same "... no variable of the user's" "" "$(grep -e ANTHROPIC -e LANTERNFISH -e own-config "$TMP/envs")"
  same "... and a throwaway directory for its internal files" 10 "$(grep -c "^CLAUDE_CODE_TMPDIR=$TMP/t/[^/]*/tmp$" "$TMP/envs")"
  same "... updates off, and no way out" "10 10" \
    "$(grep -c '^DISABLE_UPDATES=1$' "$TMP/envs") $(grep -c '^HTTPS_PROXY=http://127.0.0.1:9$' "$TMP/envs")"
done
OWN=""
same "the user's files are as they were" "mine mine settings.json settings.json" \
  "$(cat "$TMP/home/.claude/settings.json" "$TMP/own-config/settings.json" | tr '\n' ' ')$(ls -A "$TMP/home/.claude") $(ls -A "$TMP/own-config")"
same "no temporary directory is left" "" "$(ls -A "$TMP/t")"
same "a directory that is made is seen here" 1 "$(grep -c "^mktemp .*$TMP/t/" "$TMP/made")"
T="$TMP/none" run good
check "without a temporary directory it refuses" 2 "nothing was run"
same "... before claude is called" "" "$(called)"
mkdir "$TMP/own-config/t"
OWN="$TMP/own-config" T="$TMP/own-config/t" run good
check "a temporary directory in the user's configuration is refused" 2 "is in your configuration directory .*; nothing was run"
same "... before claude is called, there too" "" "$(called)"
same "... and before anything is made" "" "$(cat "$TMP/made")"
# The same directory by other names. Where the file system tells capitals apart,
# the last name is of no directory, and is refused for that.
ln -s "$TMP/own-config/t" "$TMP/link-to-t"
ln -s "$TMP/own-config" "$TMP/link-to-config"
OWN="$TMP/own-config" T="$TMP/link-to-t" run good
check "... and through a symbolic link into it" 2 "is in your configuration directory .*; nothing was run"
same "... before claude is called, by that link" "" "$(called)"
same "... and before anything is made, by that link" "" "$(cat "$TMP/made")"
OWN="$TMP/link-to-config" T="$TMP/own-config/t" run good
check "... and when the configuration directory is named by a link" 2 "is in your configuration directory .*; nothing was run"
same "... before claude is called, by that link too" "" "$(called)"
same "... and before anything is made, by that link too" "" "$(cat "$TMP/made")"
OWN="$TMP/own-config" T="$TMP/OWN-CONFIG/t" run good
check "... and in other capitals" 2 "nothing was run"
same "... before claude is called, in other capitals" "" "$(called)"
same "... and before a directory is made in them" "" "$(grep '^mkdir ' "$TMP/made")"
same "... and nothing is left there" "" "$(ls -A "$TMP/own-config/t")"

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
check "... with the pinned version" 0 '^          npm ci --prefix "\$RUNNER_TEMP/claude" --ignore-scripts '
# shellcheck disable=SC2016
check "... whose one install script it runs by name" 0 '^          node "\$RUNNER_TEMP/claude/node_modules/@anthropic-ai/claude-code/install.cjs"$'
check "... an exact Node" 0 '^          node-version: [0-9]*\.[0-9]*\.[0-9]* '
# shellcheck disable=SC2016
check "... an exact npm" 0 '^          \[ "\$(npm --version)" = [0-9]*\.[0-9]*\.[0-9]* \] || { echo "::error::'
check "... and stops when claude is not that version" 0 'echo "::error::claude is missing after the install'
check "... and the client it built" 0 'scripts/check-agent-plugin.sh --lfrg target/debug/lfrg || rc=\$?$'
# shellcheck disable=SC2016
check "... and a missing claude is a failure there" 0 '^          if \[ "\$rc" = 77 \]; then echo .*; exit 1; fi$'
# shellcheck disable=SC2016
check "... and a managed machine" 0 '^          if \[ "\$rc" = 78 \]; then echo .*; exit 1; fi$'

if [ "$FAILS" -ne 0 ]; then
  echo "$FAILS check(s) failed"
  exit 1
fi
echo "all checks passed"

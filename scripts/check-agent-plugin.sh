#!/usr/bin/env bash
# Checks the Claude Code plugin (docs/agents, .claude-plugin/marketplace.json)
# with the `claude` program itself: its validator, a real install, and, with
# --lfrg, a real start of the plugin's server.
#
#   scripts/check-agent-plugin.sh                 validate and install
#   scripts/check-agent-plugin.sh --lfrg <path>   and connect, with this lfrg
#
# Exit codes:
#   0   everything that was asked for passed
#   1   a check failed
#   2   nothing can be said: usage, a missing python3, or no throwaway
#       directory to work in
#   77  `SKIPPED: no claude`: there is no `claude` on PATH, nothing was checked.
#       The job agent-plugin in .github/workflows/ci.yml counts it as a failure.
#
# It asks no model, signs in nowhere and needs no network. `claude` gets an
# empty environment with a HOME and a CLAUDE_CONFIG_DIR of its own, in a
# temporary directory that is removed at the end: neither your settings nor a
# token of yours reaches it. Left alone, it also asks Anthropic's server for
# settings, signed out too; HTTPS_PROXY names a port of this machine where
# nothing listens, so that this goes nowhere; its retries are most of the
# minute that a run takes. --lfrg starts that lfrg against a stand-in server
# on loopback (scripts/agent-plugin/fixture_server.py) and nothing else.
#
# What it relies on, as the documentation said it on 2026-12-29:
# https://code.claude.com/docs/en/plugins/cli-reference
#   validate   "Validate a plugin manifest, a marketplace manifest, or the
#              skills, agents, and commands in a directory, and exit with a
#              code a CI job can act on."
#   --strict   "Treat warnings as errors, so unrecognized fields and missing
#              metadata that the runtime tolerates fail the run"
#   --json     "Output the validation report as one JSON object with the same
#              exit codes. Requires Claude Code v2.1.259 or later"
#   marketplace add <directory>   "Reads the directory in place."
#   list --json   "prints an array with one object per installation. [...]
#              `id`, `version`, `scope`, `enabled`, and `installPath` are always
#              present"; `errors` holds "Load errors"
# https://code.claude.com/docs/en/plugins-reference
#   "The command also checks each MCP server entry the plugin declares [...]
#   These MCP checks require Claude Code v2.1.281 or later"
# https://code.claude.com/docs/en/mcp
#   "`claude mcp list` shows a health status next to each server it lists, such
#   as `✔ Connected`, `! Needs authentication`, or `✘ Failed to connect`."
# https://code.claude.com/docs/en/permissions
#   "set `projects["<path>"].hasTrustDialogAccepted` to `true` in
#   `~/.claude.json`, where `<path>` is the repository root, or the folder
#   itself outside a repository." (Only an empty throwaway folder is trusted.)
# https://code.claude.com/docs/en/env-vars
#   CLAUDE_CONFIG_DIR: "Override the configuration directory (default:
#   `~/.claude`). All settings, session history, and plugins are stored under
#   this path."
#   DISABLE_UPDATES: "Set to `1` to block all updates including manual `claude
#   update` and `claude install`."
set -uo pipefail
export LC_ALL=C
unset BASH_ENV ENV CDPATH

ROOT="$(cd "$(dirname "$0")/.." && pwd -P)" || exit 2
PLUGIN=lanternfish@lanternfish
SERVER=plugin:lanternfish:lanternfish
NO_CLAUDE=77

stop() { echo "check-agent-plugin: $*" >&2; exit 2; }
fail() { echo "check-agent-plugin: FAIL: $*" >&2; exit 1; }

LFRG=""
case "$#:${1:-}" in
  0:) ;;
  2:--lfrg)
    { [ -f "$2" ] && [ -x "$2" ]; } || stop "no program at $2"
    LFRG="$(cd "$(dirname "$2")" && pwd -P)/$(basename "$2")" || stop "no program at $2"
    ;;
  *) stop "usage: check-agent-plugin.sh [--lfrg <path of the built lfrg>]" ;;
esac

CLAUDE="$(type -P claude)" || { echo "SKIPPED: no claude"; exit "$NO_CLAUDE"; }
case "$CLAUDE" in /*) ;; *) CLAUDE="$PWD/$CLAUDE" ;; esac
PYTHON="$(type -P python3)" || stop "python3 is missing"
LIMIT=""
! type -P timeout >/dev/null || LIMIT="$(type -P timeout) 120" # seconds for one command

# ---- the throwaway directory
TMP="" SERVER_PID=""
cleanup() {
  [ -z "$SERVER_PID" ] || { kill "$SERVER_PID" && wait "$SERVER_PID"; } 2>/dev/null
  [ -z "$TMP" ] || rm -rf "$TMP"
}
trap cleanup EXIT
trap 'exit 143' INT TERM HUP
TMP="$(mktemp -d)" || stop "no temporary directory; nothing was run"
{ [ -n "$TMP" ] && [ -d "$TMP" ]; } || stop "no temporary directory; nothing was run"
TMP="$(cd "$TMP" && pwd -P)" || stop "no temporary directory; nothing was run"
CONFIG="$TMP/config"
mkdir "$CONFIG" "$TMP/home" "$TMP/tmp" "$TMP/work" "$TMP/bin" "$TMP/xdg" || stop "cannot write to $TMP; nothing was run"

# The user's own configuration directories, which nothing here may touch.
for real in "${CLAUDE_CONFIG_DIR:-}" "${HOME:+$HOME/.claude}"; do
  { [ -n "$real" ] && [ -d "$real" ]; } || continue
  real="$(cd "$real" && pwd -P)" || stop "cannot tell where $real is; nothing was run"
  case "$CONFIG/" in
    "$real"/*) stop "the temporary directory $TMP is in your configuration directory $real; nothing was run" ;;
  esac
done

in_dir() { # directory, arguments of claude
  local dir="$1"
  shift
  { [ -n "$CONFIG" ] && [ -d "$CONFIG" ] && [ -d "$TMP/home" ]; } || stop "the throwaway configuration directory is gone"
  echo "+ claude $*" >&2
  # shellcheck disable=SC2086
  (cd "$dir" && exec env -i PATH="$TMP/bin:/usr/bin:/bin" HOME="$TMP/home" \
    CLAUDE_CONFIG_DIR="$CONFIG" XDG_CONFIG_HOME="$TMP/xdg" TMPDIR="$TMP/tmp" \
    DISABLE_UPDATES=1 DISABLE_AUTOUPDATER=1 CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC=1 \
    CLAUDE_CODE_DISABLE_OFFICIAL_MARKETPLACE_AUTOINSTALL=1 HTTPS_PROXY=http://127.0.0.1:9 \
    $LIMIT "$CLAUDE" "$@") </dev/null
}

version="$(in_dir "$TMP/work" --version)" || fail "claude --version"
pinned="$(sed -n 's/^    "@anthropic-ai\/claude-code": "\([0-9.]*\)",$/\1/p' "$ROOT/scripts/agent-plugin/package.json")"
echo "claude ${version%% *}; CI runs $pinned (scripts/agent-plugin/package.json)"

# ---- (a) the validator
in_dir "$ROOT" plugin validate . --json >"$TMP/report"
rc=$?
if [ "$rc" != 0 ]; then
  cat "$TMP/report"
  fail "the validator refuses .claude-plugin/marketplace.json (exit $rc)"
fi
echo "ok   the marketplace is valid"

# The plugin has no `version`, on purpose: with one, users would stay on an old
# skill until somebody changes it (docs/agents/README.md, and the docs check
# agent_plugin.rs). --strict makes an error of the warning about that, so this
# one warning is let through, and only when the report has nothing else.
in_dir "$ROOT" plugin validate ./docs/agents --strict --json >"$TMP/report"
rc=$?
"$PYTHON" -I - "$rc" "$TMP/report" <<'PY' || { cat "$TMP/report"; fail "the validator refuses docs/agents (exit $rc)"; }
import json, sys
rc, path = sys.argv[1:]
try:
    r = json.load(open(path, encoding="utf-8"))
    if rc == "0" and r["success"] is True:
        sys.exit(0)
    m = r["manifest"]
    only_version = (
        rc == "1" and r["strict"] is True
        and m["errors"] == [] and [w["path"] for w in m["warnings"]] == ["version"]
        and m["warnings"][0]["message"].startswith("No version specified.")
        and all(c["errors"] == [] and c["warnings"] == [] for c in r["contents"])
    )
except (ValueError, KeyError, TypeError, IndexError) as e:
    print("not a report: %r" % e, file=sys.stderr)
    only_version = False
if only_version:
    print("     (it has no version, on purpose; the report has nothing else)")
sys.exit(0 if only_version else 1)
PY
echo "ok   the plugin is valid"

# ---- (b) the install
in_dir "$ROOT" plugin marketplace add ./ || fail "the marketplace cannot be added from the working tree"
in_dir "$TMP/work" plugin install "$PLUGIN" || fail "the plugin cannot be installed"
in_dir "$TMP/work" plugin list --json >"$TMP/list" || { cat "$TMP/list"; fail "claude plugin list"; }
"$PYTHON" -I - "$PLUGIN" "$TMP/list" <<'PY' || { cat "$TMP/list"; fail "the plugin is not installed as it should be"; }
import json, sys
name, path = sys.argv[1:]
try:
    found = [p for p in json.load(open(path, encoding="utf-8")) if p["id"] == name]
except (ValueError, KeyError, TypeError) as e:
    sys.exit("not a list of plugins: %r" % e)
if len(found) != 1:
    sys.exit("%s is listed %d times" % (name, len(found)))
if found[0].get("enabled") is not True:
    sys.exit("%s is not enabled" % name)
if found[0].get("errors"):
    sys.exit("%s has load errors: %s" % (name, found[0]["errors"]))
PY
echo "ok   the plugin installs, and is listed and enabled"

# ---- (c) the connection
if [ -z "$LFRG" ]; then
  echo "NOT CHECKED: that the plugin's server connects (give --lfrg <path of the built lfrg>)"
  exit 0
fi
{ ln -s "$LFRG" "$TMP/bin/lfrg" && mkdir "$TMP/xdg/lanternfish"; } || stop "cannot write to $TMP"
TOKEN=fixture-token
"$PYTHON" -I "$ROOT/scripts/agent-plugin/fixture_server.py" "$TMP/port" "$TMP/requests" "$TOKEN" &
SERVER_PID=$!
for _ in $(seq 100); do
  [ ! -f "$TMP/port" ] || break
  kill -0 "$SERVER_PID" 2>/dev/null || break
  sleep 0.1
done
[ -f "$TMP/port" ] || stop "the stand-in server did not start"
(umask 077 && echo "$TOKEN" >"$TMP/xdg/lanternfish/token" &&
  printf 'server = "http://127.0.0.1:%s"\ntoken_file = "%s"\n' "$(cat "$TMP/port")" "$TMP/xdg/lanternfish/token" \
    >"$TMP/xdg/lanternfish/client.toml") || stop "cannot write to $TMP"
"$PYTHON" -I - "$CONFIG/.claude.json" "$TMP/work" <<'PY' || stop "the throwaway folder could not be trusted"
import json, os, sys
path, folder = sys.argv[1:]
config = json.load(open(path, encoding="utf-8")) if os.path.exists(path) else {}
config.setdefault("projects", {}).setdefault(folder, {})["hasTrustDialogAccepted"] = True
with open(path, "w", encoding="utf-8") as f:
    json.dump(config, f)
PY
in_dir "$TMP/work" mcp list >"$TMP/servers"
rc=$?
cat "$TMP/servers"
[ "$rc" = 0 ] || fail "claude mcp list (exit $rc)"
[ "$(grep -c '^[^ ]*: ' "$TMP/servers")" = 1 ] || fail "claude mcp list has another server than the plugin's, or none"
grep "^$SERVER: lfrg mcp - .*✔ Connected\$" "$TMP/servers" >/dev/null || fail "the plugin's server is not connected"
grep '^initialize$' "$TMP/requests" >/dev/null 2>&1 || fail "claude says connected, and lfrg did not reach the stand-in server"
echo "ok   the plugin's server connects through lfrg"

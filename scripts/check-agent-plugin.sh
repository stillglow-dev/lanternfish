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
#   2   nothing can be said: usage, a missing python3, no throwaway directory
#       to work in, or the time for the whole check is spent
#   77  `SKIPPED: no claude`: there is no `claude` on PATH, nothing was checked
#   78  `NOT CHECKED: managed`: with --lfrg, on a machine with a managed
#       configuration of Claude Code. The rest passed; the connection was left
#       out, because `claude mcp list` would start the organisation's servers.
# The job agent-plugin in .github/workflows/ci.yml counts 77 and 78 as failures.
#
# It asks no model, signs in nowhere and needs no network. `claude` gets an
# empty environment with a HOME and a CLAUDE_CONFIG_DIR of its own, in a
# temporary directory that is removed at the end: neither your settings nor a
# token of yours reaches it. Left alone, it also asks Anthropic's server for
# settings, signed out too; HTTPS_PROXY names a port of this machine where
# nothing listens, so that this goes nowhere; its retries are most of the two
# minutes that a run takes. The README's --sparse command names the repository on
# GitHub: git's own configuration, in the throwaway home, sends that address to
# a copy of the working tree, and the `ssh` that `claude` finds only fails.
# --lfrg starts that lfrg against a stand-in server on loopback
# (scripts/agent-plugin/fixture_server.py).
#
# Limits: 600 seconds for the whole check, so that several commands that hang end
# with a message of this script and not with the CI job, which has 20 minutes.
# Within them 300 seconds for one command of `claude`, and 60 for the stand-in
# server to write its port; each gets what is left of the 600 if that is less.
# Without a `timeout` program no command is ended: the 600 seconds are then only
# looked at before each one. AGENT_PLUGIN_CHECK_BUDGET (the whole check) and
# AGENT_PLUGIN_CHECK_START_LIMIT (the server), in whole seconds, change two of
# these. Both are for the test of this script alone.
#
# One thing a throwaway configuration directory does not keep out: what an
# administrator set for the whole machine (managed_configuration below). Claude
# Code reads it for the validator and the install too; the one step that starts
# servers is then left out (78).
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
#   --sparse   "Limit the git checkout to these directories, for monorepos.
#              `github` and `git` sources only"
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
#   CLAUDE_CODE_TMPDIR: "Override the temp directory used for internal temp
#   files. [...] Default: `/tmp` on macOS, `os.tmpdir()` on Linux and Windows."
#   DISABLE_UPDATES: "Set to `1` to block all updates including manual `claude
#   update` and `claude install`."
# https://code.claude.com/docs/en/managed-settings
#   "File-based: `managed-settings.json`, an optional `managed-settings.d/`
#   directory, and `managed-mcp.json` in the system directory:
#   `/Library/Application Support/ClaudeCode/` on macOS, `/etc/claude-code/` on
#   Linux and WSL, and `C:\Program Files\ClaudeCode\` on Windows."
#   "macOS configuration profile: the `com.anthropic.claudecode` managed
#   preferences domain." "Windows HKLM registry: [...] `Settings` under
#   `HKLM\SOFTWARE\Policies\ClaudeCode`." WSL can be told to read the Windows ones.
#   Settings from Anthropic's server need a sign-in, and there is none here.
#
# On WSL, where the Windows drive C: is: /mnt/c is only the default
# (https://learn.microsoft.com/en-us/windows/wsl/wsl-config, `root` under
# `[automount]`: "Sets the directory where fixed drives will be automatically
# mounted"). So C: is looked for in /proc/mounts and asked of WSL's `wslpath`
# ("wslpath to do WSL<->Windows path conversions",
# https://learn.microsoft.com/en-us/windows/wsl/release-notes).
#   Detected: `Program Files\ClaudeCode` on that drive, wherever it is mounted,
#   and at /mnt/c in any case; the HKLM key, asked of the reg.exe on that drive.
#   A reg.exe that is only at /mnt/c, on no drive C: found that way, is not run.
#   Not detected: anything on Windows when C: is not mounted; the HKLM key when
#   WSL may not start Windows programs; the user's own registry (HKCU), which
#   counts on WSL only when one of the others turns it on; a Windows whose
#   system drive is not C:. Written from the documentation and tested with
#   stand-ins, not on a WSL machine.
set -uo pipefail
SECONDS=0 # what BUDGET is counted by
export LC_ALL=C
unset BASH_ENV ENV CDPATH

ROOT="$(cd "$(dirname "$0")/.." && pwd -P)" || exit 2
PLUGIN=lanternfish@lanternfish
SERVER=plugin:lanternfish:lanternfish
NO_CLAUDE=77
MANAGED=78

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
TIMEOUT="$(type -P timeout)" || TIMEOUT=""
LIMIT=300 # seconds for one command
BUDGET="${AGENT_PLUGIN_CHECK_BUDGET:-600}" # and for all of them
case "$BUDGET" in [1-9] | [1-9][0-9] | [1-9][0-9][0-9]) ;; *) stop "AGENT_PLUGIN_CHECK_BUDGET is not a number from 1 to 999" ;; esac
START_LIMIT="${AGENT_PLUGIN_CHECK_START_LIMIT:-60}"
case "$START_LIMIT" in [1-9] | [1-9][0-9]) ;; *) stop "AGENT_PLUGIN_CHECK_START_LIMIT is not a number from 1 to 99" ;; esac

# Where the Windows drive C: is mounted, one directory on a line; nothing outside
# WSL. In /proc/mounts it is `C:` of type drvfs (WSL 1) or `C:\` of type 9p (WSL
# 2); a blank or a backslash in a field is written as \ and three octal digits.
windows_drive() {
  local source point type rest
  while read -r source point type rest; do
    case "$source $type" in
      [Cc]:" drvfs" | [Cc]:" 9p" | [Cc]:'\134 drvfs' | [Cc]:'\134 9p') ;;
      *) continue ;;
    esac
    printf '%b\n' "${point//\\/\\0}"
  done 2>/dev/null <"${AGENT_PLUGIN_CHECK_ROOT:-}/proc/mounts"
  if type -P wslpath >/dev/null; then # a program of WSL, not of Windows
    point="$(wslpath -u "C:\\" </dev/null 2>/dev/null)" || return 0
    case "$point" in /*) printf '%s\n' "${point%/}" ;; esac
  fi
}

# Where an administrator's configuration of Claude Code is, if there is one. It
# errs wide: anything in the system directory counts, and so does a directory
# that cannot be read. AGENT_PLUGIN_CHECK_ROOT is for the test of this script: a
# directory that stands for / here.
managed_configuration() {
  local root="${AGENT_PLUGIN_CHECK_ROOT:-}" p inside drives dirs
  drives="$(windows_drive)"
  dirs="$(printf '%s\n' /etc/claude-code "/Library/Application Support/ClaudeCode" "/mnt/c/Program Files/ClaudeCode"
    while IFS= read -r p; do [ -z "$p" ] || printf '%s\n' "$p/Program Files/ClaudeCode"; done <<<"$drives")"
  while IFS= read -r p; do
    p="$root$p"
    { [ -e "$p" ] || [ -L "$p" ]; } || continue
    if ! inside="$(ls -A "$p/" 2>/dev/null)" || [ -n "$inside" ]; then
      echo "$p"
      return 0
    fi
  done <<<"$dirs"
  # Where macOS keeps that domain: for the machine, and for one user.
  for p in "$root/Library/Managed Preferences"/{,*/}com.anthropic.claudecode.plist; do
    [ ! -e "$p" ] || { echo "$p"; return 0; }
  done
  while IFS= read -r p; do
    [ -n "$p" ] || continue
    p="$root$p/Windows/System32/reg.exe"
    if [ -x "$p" ] && "$p" query 'HKLM\SOFTWARE\Policies\ClaudeCode' </dev/null >/dev/null 2>&1; then
      echo 'HKLM\SOFTWARE\Policies\ClaudeCode'
      return 0
    fi
  done <<<"$drives"
  return 1
}

# ---- the throwaway directory
TMP="" SERVER_PID=""
cleanup() {
  [ -z "$SERVER_PID" ] || { kill "$SERVER_PID" && wait "$SERVER_PID"; } 2>/dev/null
  [ -z "$TMP" ] || rm -rf "$TMP"
}
trap cleanup EXIT
trap 'exit 143' INT TERM HUP
PARENT="$(cd "${TMPDIR:-/tmp}" 2>/dev/null && pwd -P)" || stop "no temporary directory; nothing was run"

# The user's own configuration directories, which nothing here may touch: the
# temporary directory is not made in one of them. Each directory from PARENT up
# is compared as a file, not by name: on macOS a directory has several names that
# `pwd -P` leaves as they are (other capitals, and /System/Volumes/Data in front).
for real in "${CLAUDE_CONFIG_DIR:-}" "${HOME:+$HOME/.claude}"; do
  { [ -n "$real" ] && [ -d "$real" ]; } || continue
  real="$(cd "$real" && pwd -P)" || stop "cannot tell where $real is; nothing was run"
  above="$PARENT"
  while :; do
    [ ! "${above:-/}" -ef "$real" ] || stop "the temporary directory $PARENT is in your configuration directory $real; nothing was run"
    [ -n "$above" ] || break
    above="${above%/*}"
  done
done

# With a template, because mktemp on macOS does not look at TMPDIR without one.
TMP="$(mktemp -d "$PARENT/check-agent-plugin.XXXXXX")" || stop "no temporary directory; nothing was run"
{ [ -n "$TMP" ] && [ -d "$TMP" ]; } || stop "no temporary directory; nothing was run"
TMP="$(cd "$TMP" && pwd -P)" || stop "no temporary directory; nothing was run"
CONFIG="$TMP/config"
mkdir "$CONFIG" "$TMP/config-sparse" "$TMP/home" "$TMP/tmp" "$TMP/work" "$TMP/bin" "$TMP/xdg" || stop "cannot write to $TMP; nothing was run"

spent() { stop "the $BUDGET s for the whole check are spent, in: $*"; }

# Not to be called in $(...): it ends the script when the time is spent.
in_dir() { # directory, arguments of claude
  local dir="$1" left=$((BUDGET - SECONDS)) limit="" rc
  shift
  { [ -n "$CONFIG" ] && [ -d "$CONFIG" ] && [ -d "$TMP/home" ]; } || stop "the throwaway configuration directory is gone"
  [ "$left" -gt 0 ] || spent "claude $*"
  echo "+ claude $*" >&2
  [ "$left" -lt "$LIMIT" ] || left="$LIMIT"
  # Killed 10 s later if it does not end when it is told to.
  [ -z "$TIMEOUT" ] || limit="$TIMEOUT -k 10 $left"
  # shellcheck disable=SC2086
  (cd "$dir" && exec env -i PATH="$TMP/bin:/usr/bin:/bin" HOME="$TMP/home" \
    CLAUDE_CONFIG_DIR="$CONFIG" XDG_CONFIG_HOME="$TMP/xdg" TMPDIR="$TMP/tmp" CLAUDE_CODE_TMPDIR="$TMP/tmp" \
    DISABLE_UPDATES=1 DISABLE_AUTOUPDATER=1 CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC=1 \
    CLAUDE_CODE_DISABLE_OFFICIAL_MARKETPLACE_AUTOINSTALL=1 HTTPS_PROXY=http://127.0.0.1:9 \
    $limit "$CLAUDE" "$@") </dev/null
  rc=$?
  # 124 and 137 are what timeout exits with: ended, and killed.
  case "$rc" in 124 | 137) [ "$SECONDS" -lt "$BUDGET" ] || spent "claude $*" ;; esac
  return "$rc"
}

in_dir "$TMP/work" --version >"$TMP/version" || fail "claude --version"
version="$(cat "$TMP/version")"
pinned="$(sed -n 's/^    "@anthropic-ai\/claude-code": "\([0-9.]*\)",$/\1/p' "$ROOT/scripts/agent-plugin/package.json")"
echo "claude ${version%% *}; CI runs $pinned (scripts/agent-plugin/package.json)"

# ---- (a) the validator
# With --strict every warning is an error. Each one is printed, and fails the
# check unless it is in ALLOWED.
valid() { # what it is, path
  in_dir "$ROOT" plugin validate "$2" --strict --json >"$TMP/report"
  local rc=$?
  "$PYTHON" -I - "$rc" "$TMP/report" <<'PY' || { cat "$TMP/report"; fail "the validator refuses $1 (exit $rc)"; }
import json, sys

# (the kind of manifest, the field, how the message begins)
ALLOWED = [
    # The plugin has no `version`, on purpose: with one, users would stay on an
    # old skill until somebody changes it (docs/agents/README.md, and the docs
    # check agent_plugin.rs). The validator says so for the plugin itself, and
    # again for the marketplace that lists it.
    ("plugin", "version", "No version specified."),
    ("marketplace", "plugins[0] plugin.json \u2192 version", "No version specified."),
]
sys.stdout.reconfigure(encoding="utf-8", errors="backslashreplace")
rc, path = sys.argv[1:]
try:
    r = json.load(open(path, encoding="utf-8"))
    m = r["manifest"]
    errors = m["errors"] + [e for c in r["contents"] for e in c["errors"]]
    warnings = [(m["type"], w["path"], w["message"]) for w in m["warnings"]]
    warnings += [("contents", c["file"], w["message"]) for c in r["contents"] for w in c["warnings"]]
    bad = bool(errors)
    for kind, field, message in warnings:
        known = any((kind, field) == a[:2] and message.startswith(a[2]) for a in ALLOWED)
        bad = bad or not known
        print("     warning%s: %s: %s" % (" (allowed)" if known else "", field, message))
    # The exit code has to be the one that these warnings explain.
    explained = r["strict"] is True and (rc, r["success"]) == (("1", False) if warnings else ("0", True))
except (ValueError, KeyError, TypeError, AttributeError) as e:
    sys.exit("not a report: %r" % e)
sys.exit(1 if bad or not explained else 0)
PY
  echo "ok   $1 is valid"
}
valid .claude-plugin/marketplace.json .
valid docs/agents ./docs/agents

# ---- (b) the install
installed() { # installs the plugin from the marketplace that was added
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
}
in_dir "$ROOT" plugin marketplace add ./ || fail "the marketplace cannot be added from the working tree"
installed
echo "ok   the plugin installs, and is listed and enabled"

# The --sparse line of docs/agents/README.md, as it stands there, with a
# configuration directory of its own. The repository is a copy of the documents.
GITHUB=stillglow-dev/lanternfish
sparse="$(sed -n "s|^claude \(plugin marketplace add $GITHUB --sparse .*\)\$|\1|p" "$ROOT/docs/agents/README.md")"
[ "$(grep -c . <<<"$sparse")" = 1 ] || fail "docs/agents/README.md does not have one line with --sparse"
GIT="$(type -P git)" || stop "git is missing"
in_git() { env -i PATH=/usr/bin:/bin HOME="$TMP/home" GIT_CONFIG_NOSYSTEM=1 "$GIT" "$@" </dev/null; }
{ mkdir "$TMP/repo" && cp -R "$ROOT/.claude-plugin" "$ROOT/docs" "$ROOT/README.md" "$TMP/repo/" &&
  [ -d "$TMP/repo/docs/design" ] &&
  ln -s "$GIT" "$TMP/bin/git" && printf '#!/bin/sh\nexit 255\n' >"$TMP/bin/ssh" && chmod 755 "$TMP/bin/ssh" &&
  in_git -C "$TMP/repo" init -q && in_git -C "$TMP/repo" add -A -f &&
  in_git -C "$TMP/repo" -c user.name=check -c user.email=check@example.invalid commit -q -m "the working tree"; } ||
  stop "no copy of the working tree as a repository"
for from in "https://github.com/$GITHUB" "git@github.com:$GITHUB" "ssh://git@github.com/$GITHUB"; do
  in_git config --file "$TMP/home/.gitconfig" --add "url.file://$TMP/repo.insteadOf" "$from.git" ||
    stop "no copy of the working tree as a repository"
done
read -ra words <<<"$sparse"
installed_config="$CONFIG"
CONFIG="$TMP/config-sparse"
in_dir "$TMP/work" "${words[@]}" || fail "the marketplace cannot be added with --sparse"
[ -n "$(find "$CONFIG" -name marketplace.json)" ] || fail "--sparse fetched no marketplace.json"
[ -z "$(find "$CONFIG" -path '*/docs/design/*')" ] || fail "--sparse fetched other directories too"
installed
CONFIG="$installed_config"
echo "ok   the plugin installs with the README's --sparse line"

# ---- (c) the connection
if [ -z "$LFRG" ]; then
  echo "NOT CHECKED: that the plugin's server connects (give --lfrg <path of the built lfrg>)"
  exit 0
fi
if where="$(managed_configuration)"; then
  echo "NOT CHECKED: managed: $where configures Claude Code for this whole machine, and claude mcp list would start its servers too"
  exit "$MANAGED"
fi
{ ln -s "$LFRG" "$TMP/bin/lfrg" && mkdir "$TMP/xdg/lanternfish"; } || stop "cannot write to $TMP"
printable() { tr -cd '\11\12\40-\176'; } # no control characters, and ASCII only
server_errors() { tail -n 20 "$TMP/server-errors" | printable | sed 's/^/    /' >&2; }
TOKEN=fixture-token
"$PYTHON" -I "$ROOT/scripts/agent-plugin/fixture_server.py" "$TMP/port" "$TMP/requests" "$TOKEN" 2>"$TMP/server-errors" &
SERVER_PID=$!
for _ in $(seq $((START_LIMIT * 10))); do
  [ ! -f "$TMP/port" ] || break
  kill -0 "$SERVER_PID" 2>/dev/null || break
  [ "$SECONDS" -lt "$BUDGET" ] || spent "the start of the stand-in server"
  sleep 0.1
done
if [ ! -f "$TMP/port" ]; then
  why="did not write its port within $START_LIMIT s"
  if ! kill -0 "$SERVER_PID" 2>/dev/null; then
    wait "$SERVER_PID"
    why="ended before it wrote its port (exit $?)"
    SERVER_PID=""
  fi
  echo "check-agent-plugin: the stand-in server $why; its error output ends with:" >&2
  server_errors
  exit 2
fi
port="$(cat "$TMP/port")"
case "$port" in
  [1-9] | [1-9][0-9] | [1-9][0-9][0-9] | [1-9][0-9][0-9][0-9] | [1-9][0-9][0-9][0-9][0-9]) [ "$port" -le 65535 ] ;;
  *) false ;;
esac || stop "the stand-in server's port is not a number from 1 to 65535: $(printable <<<"$port" | head -n 1)"
(umask 077 && echo "$TOKEN" >"$TMP/xdg/lanternfish/token" &&
  printf 'server = "http://127.0.0.1:%s"\ntoken_file = "%s"\n' "$port" "$TMP/xdg/lanternfish/token" \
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
server_errors
[ "$rc" = 0 ] || fail "claude mcp list (exit $rc)"
[ "$(grep -c '^[^ ]*: ' "$TMP/servers")" = 1 ] || fail "claude mcp list has another server than the plugin's, or none"
grep "^$SERVER: lfrg mcp - .*✔ Connected\$" "$TMP/servers" >/dev/null || fail "the plugin's server is not connected"
grep '^initialize$' "$TMP/requests" >/dev/null 2>&1 || fail "claude says connected, and lfrg did not reach the stand-in server"
echo "ok   the plugin's server connects through lfrg"

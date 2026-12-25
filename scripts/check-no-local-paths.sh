#!/usr/bin/env bash
# Fail if any tracked text file names a developer's machine-local path or
# account. Prints file:line for each hit and exits 1.
#
#   scripts/check-no-local-paths.sh
#
# Patterns (extended regex; the /Users/ one is case-sensitive): a macOS home directory
# (/Users/<name>), the current user's account name in a home path
# (/home/<name>/ or /Users/<name>/, taken at run time), a
# lane-worktree directory (lanternfish.wt), the screenshot directory, and the
# agent scratch directory (/private/tmp/claude-*).
# Use placeholders instead: <repo>, <worktrees>/<lane>, <data-dir>, $HOME.
#
# Exceptions live in scripts/check-no-local-paths.allow, one per line:
#   <path-prefix><TAB><reason>
# Every entry needs a reason. An entry with no reason is an error.
#
# Where it should run: before every push that publishes, and in the push checks
# in .github/workflows/maintenance.yml.
set -euo pipefail
cd "$(git rev-parse --show-toplevel)"

pat_ci='lanternfish\.wt|lanternfish-shots|/private/tmp/claude-'
# Also flag the current account name in a home path, unless it is short or
# generic. Only path-like contexts match: the bare name would hit ordinary
# words and fixture names.
me="$(id -un 2>/dev/null || true)"
case "$me" in
  root|runner|admin|user|ubuntu|ec2-user|vagrant|docker|build|builder|test|ci|git|nobody) ;;
  *) if [ "${#me}" -ge 5 ] && [[ "$me" =~ ^[A-Za-z0-9_-]+$ ]]; then pat_ci="$pat_ci|/(home|Users)/$me([^A-Za-z0-9_-]|\$)"; fi ;;
esac
pat_cs='/Users/[A-Za-z]'
allow=scripts/check-no-local-paths.allow

excl=(':!scripts/check-no-local-paths.sh' ":!$allow")
if [ -f "$allow" ]; then
  while IFS= read -r line || [ -n "$line" ]; do
    case "$line" in ''|'#'*) continue ;; esac
    prefix="${line%%$'\t'*}"
    reason="${line#*$'\t'}"
    if [ "$prefix" = "$line" ] || [ -z "${reason// /}" ]; then
      echo "check-no-local-paths: allowlist entry without a reason: $line" >&2
      exit 2
    fi
    excl+=(":!$prefix")
  done < "$allow"
fi

# git grep exits 1 when it finds nothing; more is a search that failed. About a
# file that it cannot read it only warns: what it says counts as a hit.
hits="$( { { git grep -I -n -i -E -e "$pat_ci" -- . "${excl[@]}" || [ $? -eq 1 ]; } &&
          { git grep -I -n -E -e "$pat_cs" -- . "${excl[@]}" || [ $? -eq 1 ]; }; } 2>&1 | sort -u -t: -k1,1 -k2,2n)" || {
  [ -z "$hits" ] || echo "$hits" >&2
  echo "check-no-local-paths: git grep failed; nothing is known" >&2
  exit 1
}
if [ -n "$hits" ]; then
  echo "$hits" | cut -c1-200
  echo "check-no-local-paths: local paths, or files that could not be read, are listed above; for a path use <repo>, <worktrees>, <data-dir> or \$HOME" >&2
  exit 1
fi
echo "check-no-local-paths: ok"
